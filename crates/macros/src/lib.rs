use proc_macro::TokenStream;
use quote::quote;
use serde_json::json;
use syn::{
    Error, FnArg, GenericArgument, Item, ItemMod, Lit, LitStr, Pat, PathArguments, Token, Type,
    parse::ParseStream, parse_macro_input,
};

#[proc_macro_attribute]
pub fn plugin(attr: TokenStream, input: TokenStream) -> TokenStream {
    let mut resources = json!({});
    let parser = syn::meta::parser(|meta| {
        let key = meta.path.require_ident()?.to_string();
        if !matches!(key.as_str(), "fuel" | "storage_kib") || !resources[&key].is_null() {
            return Err(meta.error("unknown or duplicate resource request"));
        }
        let n = meta
            .value()?
            .parse::<syn::LitInt>()?
            .base10_parse::<u32>()?;
        if n == 0 {
            return Err(meta.error("resource requests must be positive"));
        }
        resources[key] = n.into();
        Ok(())
    });
    parse_macro_input!(attr with parser);
    let module = parse_macro_input!(input as ItemMod);
    expand(module, resources).unwrap_or_else(|e| e.into_compile_error().into())
}

fn schema(literal: LitStr) -> syn::Result<serde_json::Value> {
    serde_json::from_str(&literal.value()).map_err(|e| Error::new_spanned(literal, e))
}

fn command_schema(
    args: &[serde_json::Value],
    attr: &syn::Attribute,
) -> syn::Result<serde_json::Value> {
    let mut properties = json!({});
    let mut required = Vec::new();
    for arg in args {
        let kind = arg["kind"].as_str().unwrap();
        if !matches!(kind, "string" | "integer" | "number" | "boolean") {
            return Err(Error::new_spanned(
                attr,
                "Discord resources cannot be API arguments",
            ));
        }
        let name = arg["name"].as_str().unwrap();
        let mut prop = json!({"type":kind, "description":arg["description"]});
        for (from, to) in [
            ("min", "minimum"),
            ("max", "maximum"),
            ("min_length", "minLength"),
            ("max_length", "maxLength"),
        ] {
            if !arg[from].is_null() {
                prop[to] = arg[from].clone();
            }
        }
        if let Some(choices) = arg["choices"].as_array() {
            let mut values = Vec::new();
            for pair in choices {
                values.push(if kind == "string" {
                    pair[1].clone()
                } else {
                    serde_json::from_str(pair[1].as_str().unwrap())
                        .map_err(|e| Error::new_spanned(attr, e))?
                });
            }
            prop["enum"] = values.into();
        }
        properties[name] = prop;
        if arg["required"] == true {
            required.push(name);
        }
    }
    required.sort_unstable();
    Ok(
        json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false}),
    )
}

fn expand(mut module: ItemMod, resources: serde_json::Value) -> syn::Result<TokenStream> {
    let package = std::env::var("CARGO_PKG_NAME").unwrap();
    let mut requires = Vec::new();
    while let Some(index) = module
        .attrs
        .iter()
        .position(|a| a.path().is_ident("requires"))
    {
        let mut dependency = json!({"operations": {}});
        module.attrs.remove(index).parse_nested_meta(|meta| {
            let key = meta.path.require_ident()?.to_string();
            let value = meta.value()?.parse::<LitStr>()?.value();
            match key.as_str() {
                "api" | "plugin" | "version" if dependency[&key].is_null() => {
                    dependency[&key] = value.into()
                }
                "json" | "file" if dependency["operations"][&value].is_null() => {
                    dependency["operations"][&value] = key.into()
                }
                _ => return Err(meta.error("unknown or duplicate dependency option")),
            }
            Ok(())
        })?;
        requires.push(dependency);
    }
    let mut provides = Vec::new();
    let mut schemas = Vec::new();
    let mut services = Vec::new();
    let Some((_, items)) = &mut module.content else {
        return Err(Error::new_spanned(
            module,
            "expected an inline plugin module",
        ));
    };
    let mut commands = Vec::new();
    let mut arms = Vec::new();
    let mut completions = Vec::new();
    let mut actions = Vec::new();
    let mut targets = Vec::new();
    for item in items.iter_mut() {
        let Item::Fn(f) = item else { continue };
        let Some(index) = f.attrs.iter().position(|a| {
            ["command", "button", "form", "provide"]
                .iter()
                .any(|name| a.path().is_ident(name))
        }) else {
            continue;
        };
        let command = f.attrs.remove(index);
        let slash = command.path().is_ident("command");
        let provider = command.path().is_ident("provide");
        let mut parameters = None;
        let mut output = None;
        let mut api = None;
        let mut result = None;
        let mut discoverable = false;
        let mut implements = None;
        let form = command.path().is_ident("form");
        let callback = command.path().is_ident("button") || form;
        let mut stable = None;
        let mut title = None;
        let mut docs = Vec::new();
        for attr in &f.attrs {
            if attr.path().is_ident("doc")
                && let syn::Expr::Lit(expr) = &attr.meta.require_name_value()?.value
                && let syn::Lit::Str(line) = &expr.lit
            {
                docs.push(line.value().trim().to_owned());
            }
        }
        let function = &f.sig.ident;
        let mut name = function.to_string();
        let mut uses = Vec::new();
        let mut private = false;
        if !matches!(command.meta, syn::Meta::Path(_)) {
            let mut path = None;
            command.parse_nested_meta(|meta| {
                if callback && meta.path.is_ident("id") && stable.is_none() {
                    stable = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if form && meta.path.is_ident("title") && title.is_none() {
                    title = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if meta.path.is_ident("uses") {
                    uses.push(meta.value()?.parse::<LitStr>()?.value());
                } else if callback {
                    return Err(meta.error("unknown or duplicate interaction option"));
                } else if meta.path.is_ident("path") && path.is_none() {
                    path = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if provider && meta.path.is_ident("implements") && implements.is_none() {
                    implements = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if provider && meta.path.is_ident("parameters") && parameters.is_none() {
                    parameters = Some(schema(meta.value()?.parse()?)?);
                } else if provider && meta.path.is_ident("result") && result.is_none() {
                    result = Some(schema(meta.value()?.parse()?)?);
                } else if meta.path.is_ident("output") && output.is_none() {
                    output = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if slash && meta.path.is_ident("api") && api.is_none() {
                    api = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if meta.path.is_ident("discoverable") && !discoverable {
                    discoverable = true;
                } else if slash && meta.path.is_ident("private") && !private {
                    private = true;
                } else if slash && meta.path.is_ident("typing") {
                    uses.push("discord.typing".into());
                } else {
                    return Err(meta.error("unknown or duplicate command option"));
                }
                Ok(())
            })?;
            if let Some(path) = path {
                name = path;
            }
        }
        let channel = uses.iter().any(|id| id == "storage.channel");
        if provider {
            let typed = parameters.is_none() && result.is_none() && output.is_none();
            let parameters = parameters.unwrap_or_else(|| {
                json!({
                    "type":"object", "properties":{}, "additionalProperties":false
                })
            });
            let output = output.unwrap_or_else(|| "json".into());
            if typed {
                let index = provides.len();
                schemas.push(quote! {
                    ::nelfie_sdk::dispatch::describe(&mut manifest["provides"][#index], self::#function);
                });
                services.push(quote! {
                    #name => ::nelfie_sdk::dispatch::provide(
                        |ctx, args| ::nelfie_sdk::json_output(&self::#function(ctx, args)?),
                        &input, settings, #channel)
                });
            } else if (output == "json") != result.is_some() {
                return Err(Error::new_spanned(
                    &command,
                    "specify a result schema for JSON or output = \"file\" for files",
                ));
            } else {
                services.push(quote! {
                    #name => ::nelfie_sdk::dispatch::provide(self::#function, &input, settings, #channel)
                });
            }
            provides.push(json!({
                "name":name, "description":docs.join(" "), "parameters":parameters,
                "output":output, "result":result, "discoverable":discoverable,
                "implements":implements, "uses":uses
            }));
            continue;
        }
        if api.is_none() && (discoverable || output.is_some()) {
            return Err(Error::new_spanned(
                &command,
                "discoverable and output require an API",
            ));
        }
        let mut arguments = Vec::new();
        let mut api_values = Vec::new();
        let mut values = Vec::new();
        let mut params = Vec::new();
        for arg in &mut f.sig.inputs {
            let FnArg::Typed(input) = arg else {
                return Err(Error::new_spanned(arg, "expected a typed parameter"));
            };
            let Pat::Ident(param) = input.pat.as_ref() else {
                return Err(Error::new_spanned(&input.pat, "expected a parameter name"));
            };
            if let Type::Reference(reference) = input.ty.as_ref()
                && let Type::Path(path) = reference.elem.as_ref()
                && path.path.segments.last().unwrap().ident == "Context"
            {
                params.push(quote!(&__context));
                continue;
            }
            let Some(index) = input.attrs.iter().position(|a| a.path().is_ident("arg")) else {
                return Err(Error::new_spanned(
                    &input.pat,
                    "expected #[arg(\"description\")]",
                ));
            };
            let key = param.ident.to_string();
            let (kind, required) = argument_type(&input.ty)?;
            let mut argument = json!({"name":key,"kind":kind,"required":required});
            input.attrs.remove(index).parse_args_with(|args: ParseStream| {
                argument["description"] = args.parse::<LitStr>()?.value().into();
                while !args.is_empty() {
                    args.parse::<Token![,]>()?;
                    if args.is_empty() { break; }
                    let option = args.parse::<syn::Ident>()?;
                    let field = option.to_string();
                    if !argument[&field].is_null() {
                        return Err(Error::new_spanned(option, "duplicate argument option"));
                    }
                    if field == "choices" {
                        let choices;
                        syn::parenthesized!(choices in args);
                        let entries = choices.parse_terminated(|input| {
                            let label = input.parse::<LitStr>()?.value();
                            input.parse::<Token![=]>()?;
                            let value = input.parse::<LitStr>()?.value();
                            Ok((label, value))
                        }, Token![,])?;
                        if entries.is_empty() {
                            return Err(choices.error("expected one or more choices"));
                        }
                        argument["choices"] = json!(entries.into_iter().collect::<Vec<_>>());
                        continue;
                    }
                    args.parse::<Token![=]>()?;
                    argument[&field] = match field.as_str() {
                        "min" | "max" | "min_length" | "max_length" => {
                            let literal = args.parse::<Lit>()?;
                            let digits = match &literal {
                                Lit::Int(n) => n.base10_digits(),
                                Lit::Float(n) => n.base10_digits(),
                                _ => return Err(Error::new_spanned(literal, "expected a numeric literal")),
                            };
                            serde_json::Value::Number(digits.parse().map_err(|_| Error::new_spanned(&literal, "invalid number"))?)
                        }
                        "autocomplete" if !callback => {
                            let complete = args.parse::<syn::Path>()?;
                            completions.push(quote! {
                                (#name, #key) => {
                                    let __args = std::mem::take(&mut request.arguments);
                                    let (_, __value) = __args.iter().find(|(key,_)| key == #key)
                                        .ok_or_else(|| format!("補完対象の引数がありません: {}", #key))?;
                                    #complete(&::nelfie_sdk::dispatch::context(request), __value, &__args)
                                }
                            });
                            json!(true)
                        }
                        _ => return Err(Error::new_spanned(option, "unknown argument option")),
                    };
                }
                Ok(())
            })?;
            arguments.push(argument);
            let var = quote::format_ident!("__value_{}", values.len());
            let value = quote!(::nelfie_sdk::dispatch::take(&mut __args, #key)?);
            let value = if required {
                quote!(#value.ok_or_else(|| format!("引数 {} が必要です", #key))?)
            } else {
                value
            };
            if api.is_some() {
                let ty = &input.ty;
                api_values.push(
                    quote!(let #var: #ty = ::nelfie_sdk::dispatch::api_arg(&mut __args, #key)?;),
                );
            }
            values.push(quote!(let #var = #value;));
            params.push(quote!(#var));
        }
        if callback {
            if form && title.is_none() {
                return Err(Error::new_spanned(
                    command,
                    "expected #[form(title = \"...\")]",
                ));
            }
            let fixed = stable.is_some();
            let target = stable.unwrap_or(name);
            targets.push(quote! { pub const #function: &str = #target; });
            actions.push(
                json!({"name":target,"fixed":fixed,"title":title,"fields":arguments,"uses":uses}),
            );
            name = format!(":{target}");
        } else {
            let mut definition =
                json!({"name":name,"description":docs.join(" "),"arguments":arguments});
            if let Some(id) = api {
                let output = output.unwrap_or_else(|| "json".into());
                let parameters = command_schema(&arguments, &command)?;
                let result = (output == "json").then(|| json!({"type":"string"}));
                provides.push(json!({
                    "name":id, "description":docs.join(" "), "parameters":parameters,
                    "output":output, "result":result, "discoverable":discoverable, "uses":uses
                }));
                services.push(quote! {
                    #id => ::nelfie_sdk::dispatch::provide(|__context, mut __args: ::nelfie_sdk::dispatch::Arguments| {
                        #(#api_values)*
                        let response = ::nelfie_sdk::dispatch::Response::into_response(self::#function(#(#params),*))?;
                        ::nelfie_sdk::dispatch::api_output(response)
                    }, &input, settings, #channel)
                });
            }
            if !uses.is_empty() {
                definition["uses"] = uses.into();
            }
            if private {
                definition["private"] = true.into();
            }
            commands.push(definition);
        }
        arms.push(quote! {
            #name => {
                let mut __args = std::mem::take(&mut request.arguments);
                #(#values)*
                if let Some((key, _)) = __args.first() {
                    return Err(format!("未知または重複した引数です: {key}"));
                }
                let __context = ::nelfie_sdk::dispatch::context(request);
                ::nelfie_sdk::dispatch::Response::into_response(self::#function(#(#params),*))
            }
        });
    }
    let mut manifest = json!({
        "id": package,
        "version": std::env::var("CARGO_PKG_VERSION").unwrap(),
        "description": std::env::var("CARGO_PKG_DESCRIPTION").unwrap(),
        "commands": commands,
        "requires": requires,
        "provides": provides,
        "actions": actions
    });
    if !resources.as_object().unwrap().is_empty() {
        manifest["resources"] = resources;
    }
    let manifest = manifest.to_string();
    let manifest = if schemas.is_empty() {
        quote!(#manifest.to_owned())
    } else {
        quote! {
            let mut manifest = ::nelfie_sdk::dispatch::manifest(#manifest);
            #(#schemas)*
            manifest.to_string()
        }
    };
    if !targets.is_empty() {
        items.push(syn::parse_quote! {
            #[allow(non_upper_case_globals)]
            mod actions { #(#targets)* }
        });
    }
    items.push(syn::parse_quote!(
        struct __Plugin;
    ));
    items.push(syn::parse_quote! {
        impl ::nelfie_sdk::bindings::Guest for __Plugin {
            fn manifest() -> String { #manifest }

            fn provide(operation: String, input: String, settings: Vec<(String,String)>) -> Result<::nelfie_sdk::ApiOutput, String> {
                match operation.as_str() {
                    #(#services,)*
                    _ => Err(format!("未定義の API 操作です: {operation}")),
                }
            }

            #[allow(unused_mut)]
            fn complete(mut request: ::nelfie_sdk::bindings::CommandRequest, focused: String) -> Result<Vec<(String,String)>,String> {
                match (request.command.as_str(), focused.as_str()) {
                    #(#completions,)*
                    _ => Err(format!("未知の補完対象です: {focused}")),
                }
            }

            fn handle(mut request: ::nelfie_sdk::bindings::CommandRequest) -> Result<::nelfie_sdk::CommandResponse,String> {
                match request.command.as_str() {
                    #(#arms,)*
                    name => Err(format!("未知のコマンドです: {name}")),
                }
            }
        }
    });
    items.push(syn::parse_quote!(::nelfie_sdk::bindings::export!(__Plugin with_types_in ::nelfie_sdk::bindings);));
    Ok(quote!(#module).into())
}

fn argument_type(ty: &Type) -> syn::Result<(&'static str, bool)> {
    let (ty, required) = match ty {
        Type::Path(path) if path.path.segments.last().unwrap().ident == "Option" => {
            let PathArguments::AngleBracketed(args) = &path.path.segments.last().unwrap().arguments
            else {
                return Err(Error::new_spanned(ty, "expected Option<T>"));
            };
            let Some(GenericArgument::Type(inner)) = args.args.first() else {
                return Err(Error::new_spanned(ty, "expected Option<T>"));
            };
            (inner, false)
        }
        _ => (ty, true),
    };
    let Type::Path(path) = ty else {
        return Err(Error::new_spanned(ty, "expected an argument type"));
    };
    let kind = match path
        .path
        .segments
        .last()
        .unwrap()
        .ident
        .to_string()
        .as_str()
    {
        "String" => "string",
        "i64" => "integer",
        "bool" => "boolean",
        "f64" => "number",
        "UserId" => "user",
        "ChannelId" => "channel",
        "RoleId" => "role",
        "MentionableId" => "mentionable",
        "AttachmentId" => "attachment",
        _ => return Err(Error::new_spanned(ty, "unsupported argument type")),
    };
    Ok((kind, required))
}

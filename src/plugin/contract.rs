use std::collections::BTreeSet;
use std::io::Cursor;

use anyhow::{Result, anyhow, ensure};
use cddl_cat::context::BasicContext;
use cddl_cat::ivt::{Control, Node, RulesByName};
use ciborium::Value;
use serde::{Deserialize, Deserializer};

const MAX_SCHEMA_BYTES: usize = 8 * 1024;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

pub(crate) struct Schema {
    root: String,
    context: BasicContext,
}

impl Schema {
    fn parse(text: &str) -> Result<Self> {
        ensure!(
            text.len() <= MAX_SCHEMA_BYTES,
            "CDDL schema exceeds the size limit"
        );
        check_schema_depth(text)?;
        let ast = cddl_cat::parser::parse_cddl(text).map_err(|_| anyhow!("invalid CDDL"))?;
        let root = ast
            .rules
            .first()
            .ok_or_else(|| anyhow!("CDDL has no root rule"))?
            .name
            .clone();
        let rules = cddl_cat::flatten::flatten(&ast).map_err(|_| anyhow!("unsupported CDDL"))?;
        ensure!(rules.len() == ast.rules.len(), "duplicate CDDL rule");
        ensure!(
            rules[&root].generic_parms.is_empty(),
            "CDDL root rule cannot be generic"
        );
        for rule in rules.values() {
            check_refs(&rule.node, &rules, &rule.generic_parms)?;
        }
        Ok(Self {
            root,
            context: BasicContext::new(rules),
        })
    }

    pub(crate) fn validate(&self, payload: &[u8]) -> Result<()> {
        ensure!(
            payload.len() <= MAX_PAYLOAD_BYTES,
            "CBOR payload exceeds the size limit"
        );
        let mut cursor = Cursor::new(payload);
        let value = ciborium::de::from_reader_with_recursion_limit(&mut cursor, 32)
            .map_err(|_| anyhow!("invalid CBOR"))?;
        ensure!(
            cursor.position() as usize == payload.len(),
            "trailing CBOR data"
        );
        check_map_keys(&value)?;
        cddl_cat::cbor::validate_cbor(&self.context.rules[&self.root], &value, &self.context)
            .map_err(|_| anyhow!("CBOR does not satisfy its CDDL contract"))
    }
}

impl<'de> Deserialize<'de> for Schema {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

fn check_schema_depth(text: &str) -> Result<()> {
    let mut closers = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let mut comment = false;
    for byte in text.bytes() {
        if comment {
            comment = byte != b'\n';
        } else if let Some(delimiter) = quote {
            if !escaped && byte == delimiter {
                quote = None;
            }
            escaped = !escaped && byte == b'\\';
        } else {
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b';' => comment = true,
                b'(' | b'[' | b'{' | b'<' => {
                    ensure!(closers.len() < 32, "CDDL nesting exceeds the limit");
                    closers.push(match byte {
                        b'(' => b')',
                        b'[' => b']',
                        b'{' => b'}',
                        _ => b'>',
                    });
                }
                b')' | b']' | b'}' | b'>' if closers.last() == Some(&byte) => {
                    closers.pop();
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn check_refs(node: &Node, rules: &RulesByName, parameters: &[String]) -> Result<()> {
    let children = match node {
        Node::Literal(_) | Node::PreludeType(_) => return Ok(()),
        Node::Rule(reference) | Node::Unwrap(reference) | Node::Choiceify(reference) => {
            let arity = if parameters.contains(&reference.name) {
                0
            } else {
                rules
                    .get(&reference.name)
                    .ok_or_else(|| anyhow!("unresolved CDDL rule"))?
                    .generic_parms
                    .len()
            };
            ensure!(
                arity == reference.generic_args.len(),
                "invalid CDDL rule arguments"
            );
            &reference.generic_args
        }
        Node::Choice(choice) => &choice.options,
        Node::Map(map) => &map.members,
        Node::Array(array) | Node::ChoiceifyInline(array) => &array.members,
        Node::Group(group) => &group.members,
        Node::Occur(occur) => return check_refs(&occur.node, rules, parameters),
        Node::KeyValue(pair) => return check_pair(&pair.key, &pair.value, rules, parameters),
        Node::Range(range) => return check_pair(&range.start, &range.end, rules, parameters),
        Node::Control(control) => {
            let (target, bound) = match control {
                Control::Size(op) => (&op.target, &op.size),
                Control::Lt(op) => (&op.target, &op.lt),
                Control::Le(op) => (&op.target, &op.le),
                Control::Gt(op) => (&op.target, &op.gt),
                Control::Ge(op) => (&op.target, &op.ge),
                Control::Regexp(_) => return Ok(()),
                // Embedded CBOR would need its own duplicate-key and trailing-byte checks.
                _ => anyhow::bail!("unsupported CDDL control"),
            };
            return check_pair(target, bound, rules, parameters);
        }
    };
    for child in children {
        check_refs(child, rules, parameters)?;
    }
    Ok(())
}

fn check_pair(a: &Node, b: &Node, rules: &RulesByName, parameters: &[String]) -> Result<()> {
    check_refs(a, rules, parameters)?;
    check_refs(b, rules, parameters)
}

fn check_map_keys(value: &Value) -> Result<()> {
    match value {
        Value::Map(entries) => {
            let mut keys = BTreeSet::new();
            for (key, value) in entries {
                check_map_keys(key)?;
                check_map_keys(value)?;
                let key = cddl_cat::value::Value::try_from(key)?;
                ensure!(keys.insert(key), "duplicate CBOR map key");
            }
        }
        Value::Array(items) => {
            for item in items {
                check_map_keys(item)?;
            }
        }
        Value::Tag(_, _) => anyhow::bail!("unsupported CBOR tag"),
        _ => {}
    }
    Ok(())
}

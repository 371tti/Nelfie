// Compiling these modules checks that Wasmtime can generate host bindings
// for both sides of the published contract, including native async types.
mod client {
    wasmtime::component::bindgen!({
        path: "docs/wasi-api-scopes/wit",
        world: "contract-client",
        imports: { default: async | trappable },
    });
}

mod service {
    wasmtime::component::bindgen!({
        path: "docs/wasi-api-scopes/wit",
        world: "contract-service",
        exports: { default: async },
    });
}

#![deny(unknown_lints, ban_tool_argv_outside_manifest)]
#![allow(dead_code)]

struct TypedRequest;

fn execute_typed(_req: TypedRequest) {}

fn clean_client() {
    execute_typed(TypedRequest);
}

fn main() {}

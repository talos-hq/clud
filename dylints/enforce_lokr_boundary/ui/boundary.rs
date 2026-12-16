// Fixture crate under `ui/crates/clud-bin/src/` exercises both disallowed
// direct calls outside the lokr boundary and permitted calls inside it (#3103).
#![allow(dead_code, unused_imports)]

mod keyring {
    pub struct Entry;
    impl Entry {
        pub fn new(_s: &str, _u: &str) -> Self {
            Self
        }
    }
}

mod rpassword {
    pub fn prompt_password(_p: &str) -> &'static str {
        ""
    }
}

mod lokr {
    pub fn scan() {}
}

mod which {
    pub fn which(_name: &str) -> Option<&'static str> {
        None
    }
}

#[path = "crates/clud-bin/src/secret_prompt/inside.rs"]
mod inside;

#[path = "crates/clud-bin/src/outside.rs"]
mod outside;

fn main() {}

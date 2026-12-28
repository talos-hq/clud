#[allow(dead_code)]
#[derive(Clone, Copy)]
enum Os {
    Linux,
    MacOs,
    Windows,
}

#[allow(dead_code)]
struct TargetTriple {
    os: Os,
}

impl TargetTriple {
    const fn is_linux(&self) -> bool {
        matches!(self.os, Os::Linux)
    }
}

fn main() {
    let triple = TargetTriple { os: Os::Linux };
    let _ = triple.is_linux();
}

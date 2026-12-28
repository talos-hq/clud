#[allow(dead_code)]
#[derive(Clone, Copy)]
enum HostOs {
    Linux,
    MacOs,
    Windows,
}

fn opener(os: HostOs) -> &'static str {
    match os {
        HostOs::MacOs => "open",
        HostOs::Windows => "rundll32.exe",
        HostOs::Linux => "xdg-open",
    }
}

fn main() {
    let _ = opener(HostOs::Linux);
    let _ = std::env::consts::EXE_SUFFIX;
}

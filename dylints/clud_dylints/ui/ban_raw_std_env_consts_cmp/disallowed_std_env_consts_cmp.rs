fn is_windows() -> bool {
    std::env::consts::OS == "windows"
}

fn is_not_x64() -> bool {
    std::env::consts::ARCH != "x86_64"
}

fn is_unix_family() -> bool {
    std::env::consts::FAMILY == "unix"
}

fn opener() -> &'static str {
    match std::env::consts::OS {
        "macos" => "open",
        "windows" => "rundll32.exe",
        _ => "xdg-open",
    }
}

fn device_model() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn main() {
    let _ = (
        is_windows(),
        is_not_x64(),
        is_unix_family(),
        opener(),
        device_model(),
    );
}

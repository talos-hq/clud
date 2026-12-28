fn is_msvc(target: &str) -> bool {
    target.ends_with("-pc-windows-msvc")
}

fn is_linux(target: &str) -> bool {
    target.contains("-linux-")
}

fn is_darwin(target: &str) -> bool {
    target.contains("apple-darwin")
}

fn is_arm64(target: &str) -> bool {
    target.starts_with("aarch64-")
}

fn is_linux_x64(target: &str) -> bool {
    target == "x86_64-unknown-linux-gnu"
}

fn label(target: &str) -> &'static str {
    match target {
        "aarch64-unknown-linux-musl" => "linux-arm64-musl",
        _ => "other",
    }
}

fn main() {
    let _ = (
        is_msvc("x86_64-pc-windows-msvc"),
        is_linux("x86_64-unknown-linux-gnu"),
        is_darwin("aarch64-apple-darwin"),
        is_arm64("aarch64-unknown-linux-gnu"),
        is_linux_x64("x86_64-unknown-linux-gnu"),
        label("aarch64-unknown-linux-musl"),
    );
}

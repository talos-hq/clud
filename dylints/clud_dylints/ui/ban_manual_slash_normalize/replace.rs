fn main() {
    let path = String::from("a\\b");
    let _ = path.replace('\\', "/");
    let _ = path.replace('\\', "-");
    let _ = path.replace('_', "/");
}

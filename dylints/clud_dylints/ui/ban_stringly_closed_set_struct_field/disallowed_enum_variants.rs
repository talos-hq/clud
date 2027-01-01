#[allow(dead_code)]
enum Request {
    Ping,
    Named(String),
    Track {
        path: String,
        kind: String,
    },
    List {
        backend: Option<String>,
        launch_mode: &'static str,
    },
}

fn main() {}

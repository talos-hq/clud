mod running_process {
    pub mod broker {
        pub mod server {
            pub fn local_socket_name(path: &str) -> String {
                path.to_owned()
            }
        }
    }
}

struct WindowsPipeName(String);

impl WindowsPipeName {
    fn parse(raw: &str) -> Result<Self, ()> {
        Ok(Self(raw.to_owned()))
    }
    fn as_str(&self) -> &str {
        &self.0
    }
}

fn main() {
    let _ = running_process::broker::server::local_socket_name("clud.sock");
    let pipe = WindowsPipeName::parse("clud-sudo-1234").unwrap();
    let _ = pipe.as_str();
}

use std::io::{stderr, Write};

pub fn disallowed_in_live_tui() {
    eprintln!("raw stderr leak");
    eprint!("raw stderr leak 2");
    let _ = writeln!(std::io::stderr(), "raw stderr handle");
    let _ = format!("{}", {
        eprintln!("nested macro leak");
        ""
    });
    let _ = stderr();
    crate::terminal::enable_raw_mode();
}

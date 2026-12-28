use std::io::Write;

pub fn permitted_raw_mode_and_fallible_stderr() {
    crate::terminal::enable_raw_mode();
    let _ = writeln!(
        std::io::stderr().lock(),
        "fallible stderr is permitted in loop_console.rs"
    );
}

pub fn disallowed_panicking_eprint_in_loop_console() {
    eprintln!("panics on EIO/EPIPE");
    eprint!("panics on EIO/EPIPE");
    let _ = format!("{}", {
        eprintln!("nested panicking eprintln");
        ""
    });
}

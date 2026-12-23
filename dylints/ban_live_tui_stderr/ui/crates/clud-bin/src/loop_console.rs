pub fn permitted_raw_mode_and_stderr() {
    crate::terminal::enable_raw_mode();
    eprintln!("permitted in loop_console.rs");
}

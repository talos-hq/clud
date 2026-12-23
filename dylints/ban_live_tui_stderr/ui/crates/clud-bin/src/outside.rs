pub fn cli_outside_protected_module() {
    eprintln!("cli stderr is allowed here");
    crate::terminal::enable_raw_mode();
}

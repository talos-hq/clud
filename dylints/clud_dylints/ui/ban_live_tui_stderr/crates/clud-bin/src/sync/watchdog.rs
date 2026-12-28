use std::io::Write;

pub fn disallowed_in_watchdog() {
    eprintln!("raw watchdog stderr leak");
    let _ = writeln!(std::io::stderr(), "raw watchdog stderr handle");
}

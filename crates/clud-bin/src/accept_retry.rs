//! What a long-running `accept()` loop does with an error.

/// Test support: rerun one test alone under a low open-file limit.
#[cfg(test)]
pub(crate) mod low_fd {
    use std::fs::File;
    use std::time::Duration;

    use crate::platform::host;
    use crate::subprocess::ManagedSubprocess;

    const CHILD: &str = "CLUD_LOW_FD_TEST_CHILD";

    /// `true` inside the limited child. In the parent, run that child, assert
    /// it passed, and return `false`. Windows has no such limit: skipped.
    pub(crate) fn in_low_fd_child(module: &str, test: &str) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        if host::WINDOWS {
            return false;
        }
        let (_, module) = module.split_once("::").expect("crate prefix");
        let executable = std::env::current_exe().expect("test binary");
        let argv = [
            "sh",
            "-c",
            "ulimit -n 96 && exec \"$0\" \"$@\"",
            &executable.to_string_lossy(),
            &format!("{module}::{test}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]
        .map(str::to_string)
        .to_vec();
        let mut env = std::env::vars().collect::<Vec<_>>();
        env.push((CHILD.to_string(), "1".to_string()));
        let child = ManagedSubprocess::start(argv, None, env, true, None).expect("limited child");
        let mut output = Vec::new();
        loop {
            match child.read_stdout(Some(Duration::from_secs(60))) {
                running_process::ReadStatus::Line(line) => {
                    output.extend(line);
                    output.push(b'\n');
                }
                running_process::ReadStatus::Timeout => {
                    let _ = child.kill();
                    break;
                }
                running_process::ReadStatus::Eof => break,
            }
        }
        let code = child.wait(Some(Duration::from_secs(10)));
        let output = String::from_utf8_lossy(&output);
        assert!(
            code == Ok(0) && output.contains("1 passed"),
            "{code:?}\n{output}"
        );
        false
    }

    /// Holds descriptors until dropped, leaving exactly one free.
    pub(crate) struct Exhausted(#[allow(dead_code)] Vec<File>);

    impl Exhausted {
        pub(crate) fn all_but_one() -> Self {
            let mut held = Vec::new();
            let full = loop {
                match File::open("/dev/null") {
                    Ok(file) => held.push(file),
                    Err(error) => break error,
                }
                assert!(held.len() < 4096, "the limit is not low");
            };
            assert!(
                kernal_api::resources_signals_fd_exhaustion(&full),
                "{full}"
            );
            held.pop();
            Self(held)
        }
    }
}

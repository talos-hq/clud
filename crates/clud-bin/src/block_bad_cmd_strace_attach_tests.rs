//! talos-hq/clud#2998: `strace`/`ltrace` attach without a seccomp filter
//! stops every syscall of every tracee for one tracer; refused.

use super::tests::temp_env;
use super::*;

fn reason_with_override(command: &str, value: &str) -> Option<String> {
    let mut reason = Some(String::new());
    temp_env(BAD_CMD_OVERRIDE_ENV, value, || {
        reason = evaluate_command(command, None, false, &[]).reason;
    });
    reason
}

fn denial(command: &str) -> String {
    reason_with_override(command, "unrelated-rule:reason")
        .unwrap_or_else(|| panic!("{command} should be denied"))
}

fn allowed(command: &str) -> bool {
    reason_with_override(command, "unrelated-rule:reason").is_none()
}

#[test]
fn unfiltered_attach_is_refused_and_names_seccomp_bpf() {
    for command in [
        "strace -e trace=kill -p 1234",
        "strace -p1234",
        "strace --attach=1234",
        "strace --attach 1234 -f",
        "sudo strace -f -p 1234",
        "timeout 640 strace -qq -tt -e trace=kill,tgkill -e signal=none -p 1 -p 2",
    ] {
        let reason = denial(command);
        assert!(
            reason.contains("[strace-attach-unfiltered]"),
            "{command}: {reason}"
        );
        assert!(reason.contains("--seccomp-bpf"), "{command}: {reason}");
        assert!(reason.contains(BAD_CMD_OVERRIDE_ENV), "{command}: {reason}");
    }
}

#[test]
fn filtered_attach_to_few_pids_is_allowed() {
    for command in [
        "strace --seccomp-bpf -f -e trace=kill -p 1234",
        "sudo -n strace --seccomp-bpf -f -p 1 -p 2 -p 3 -p 4 -p 5 -p 6 -p 7 -p 8",
        "strace --seccomp-bpf -f -p 1,2,3",
    ] {
        assert!(allowed(command), "{command} should be allowed");
    }
}

#[test]
fn filtered_attach_to_more_than_the_limit_is_refused() {
    for command in [
        "strace --seccomp-bpf -f -p 1 -p 2 -p 3 -p 4 -p 5 -p 6 -p 7 -p 8 -p 9",
        "strace --seccomp-bpf -f -p 1,2,3,4,5,6,7,8,9",
        r#"strace --seccomp-bpf -f -p "1 2 3 4 5 6 7 8 9""#,
        "strace --seccomp-bpf -f -p $(pgrep -u niteris)",
    ] {
        let reason = denial(command);
        assert!(
            reason.contains("[strace-attach-unfiltered]"),
            "{command}: {reason}"
        );
        assert!(reason.contains('8'), "{command}: {reason}");
    }
}

#[test]
fn launch_mode_is_unaffected() {
    for command in [
        "strace -f ./cmd",
        "strace -f -e trace=kill -o out.txt ./cmd --flag -p 3",
        "ltrace ./cmd",
        "echo strace -p 1234",
    ] {
        assert!(allowed(command), "{command} should be allowed");
    }
}

#[test]
fn ltrace_attach_is_refused() {
    for command in ["ltrace -p 1234", "sudo ltrace -f -p1234"] {
        let reason = denial(command);
        assert!(
            reason.contains("[strace-attach-unfiltered]"),
            "{command}: {reason}"
        );
    }
}

#[test]
fn override_bypasses_every_refusal() {
    for command in [
        "strace -e trace=kill -p 1234",
        "strace --seccomp-bpf -f -p 1,2,3,4,5,6,7,8,9",
        "ltrace -p 1234",
    ] {
        let reason =
            reason_with_override(command, "strace-attach-unfiltered:one short-lived tracee");
        assert!(
            reason.is_none(),
            "{command}: override should allow: {reason:?}"
        );
    }
    let reason = reason_with_override("strace -p 1", "strace-attach-unfiltered:")
        .expect("an override without a reason is rejected");
    assert!(reason.contains("strace-attach-unfiltered"), "{reason}");
}

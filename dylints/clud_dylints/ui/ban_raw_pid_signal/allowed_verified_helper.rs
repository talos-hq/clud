struct VerifiedKillableProcess(u32);

mod process_tree {
    use super::VerifiedKillableProcess;

    pub fn kill_verified_tree(_target: VerifiedKillableProcess) {}
}

mod process_utils {
    use super::VerifiedKillableProcess;

    pub fn signal_verified_tree(_target: VerifiedKillableProcess, _sig: i32) {}
}

fn main() {
    let target = VerifiedKillableProcess(12345);
    process_tree::kill_verified_tree(target);
    let target2 = VerifiedKillableProcess(12345);
    process_utils::signal_verified_tree(target2, 15);
}

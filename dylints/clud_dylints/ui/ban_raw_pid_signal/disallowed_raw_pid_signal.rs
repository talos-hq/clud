mod process_tree {
    pub fn kill_tree(_pid: u32) {}
    pub fn kill_tree_filtered(_pid: u32, _may_kill: &dyn Fn(u32) -> bool) {}

    pub struct TopologySnapshot;

    impl TopologySnapshot {
        pub fn kill_tree_filtered(&self, _pid: u32, _may_kill: &dyn Fn(u32) -> bool) {}
    }
}

mod process_utils {
    pub fn signal_process_tree(_pid: u32, _sig: i32) {}
}

fn main() {
    process_tree::kill_tree(12345);
    process_tree::kill_tree_filtered(12345, &|_| true);
    let snap = process_tree::TopologySnapshot;
    snap.kill_tree_filtered(12345, &|_| true);
    process_utils::signal_process_tree(12345, 9);
}

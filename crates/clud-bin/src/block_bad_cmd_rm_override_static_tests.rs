//! Statically known targets and read-only mentions (#3724). Every accepted
//! form has a refused twin that differs only in what makes it unsafe.

use std::path::Path;

use super::{reason_in, REFUSAL};

fn reason(command: &str) -> Option<String> {
    reason_under(Path::new("/home/user"), command)
}

fn reason_under(home: &Path, command: &str) -> Option<String> {
    reason_in(
        command,
        crate::block_bad_cmd::ShellDialect::Posix,
        Some(Path::new("/repo")),
        Some(home),
    )
}

fn assert_accepted(commands: &[&str]) {
    for command in commands {
        assert_eq!(reason(command), None, "{command}");
    }
}

fn assert_unverifiable(commands: &[&str]) {
    for command in commands {
        let got = reason(command).unwrap_or_else(|| panic!("accepted: {command}"));
        assert!(got.starts_with("[unverifiable-target]"), "{command}: {got}");
    }
}

fn assert_settings_write(commands: &[&str]) {
    for command in commands {
        assert_eq!(reason(command).as_deref(), Some(REFUSAL), "{command}");
    }
}

#[test]
fn targets_built_from_literal_variables_are_accepted() {
    assert_accepted(&[
        // The reported command.
        "S=/home/user/.clud/tmp/pad\nmkdir -p $S/ovl && cp -r python/z $S/ovl/ && \
         for m in . fingerprint watcher; do cp $S/pkg/$m/_native.so $S/ovl/$m/; done",
        "S=/srv/pad; M=x; cp a $S/$M/b",
        "S=/srv/pad; M=x; echo x > $S/$M/out.txt",
        "S=/srv/pad; M=x; echo x | tee $S/$M/out.txt",
        "S=/srv/pad; for v in 1 2; do cp -r $S/c$v/old $S/c$v/x; done",
        "S=/srv/pad; for a in 1 2; do for b in 3 4; do mv t $S/$a/$b/x; done; done",
        "S=/srv/pad; for m in a b; do D=$S/$m/q; cp a $D; done",
        "S=/srv/pad && mkdir -p $S/x; M=x; cp a $S/$M/b",
        "cd sub && S=/srv/pad && M=x && cp a $S/$M/b",
        "source env.sh; S=/srv/pad; M=x; cp a $S/$M/b",
        "S=/srv/pad; M=x; cp a \"$S\"/$M/b",
        "S=/srv/pad; echo x > $S/out.txt",
        "S=/srv/pad; M=x; cp settings.json $S/$M/",
    ]);
}

#[test]
fn targets_that_resolve_to_the_settings_file_are_refused() {
    assert_settings_write(&[
        "F=~/.clud/settings.json; echo x > $F",
        "D=~/.clud; echo x > $D/settings.json",
        "S=/home/user; for m in a .clud; do cp a $S/$m/settings.json; done",
        "S=/home; U=user; echo x > $S/$U/.clud/settings.json",
        // Spelled so that only evaluation, not the text, shows the target.
        "S=/home/user/.c; E=lud; F=settings; cp a ${S}$E/$F.json",
        "S=/home/user; E=lud; F=settings; cp a $S/.c$E/$F.json",
        "S=/home/user; E=lud; F=settings; echo x > $S/.c$E/$F.json",
        "S=/home/user; E=lud; F=settings; X=/tmp/a; X=$S/.c$E/$F.json; echo x > $X",
        "S=/home/user; E=lud; F=settings; cp a $S/x/../.c$E/$F.json",
        "S=/home/user; E=lud; for m in .. ; do cp a $S/x/$m/.c$E/set*; done",
        "S=/home/user; E=lud; echo x > $S/.c$E/set*",
    ]);
}

#[test]
fn copies_into_the_settings_directory_are_refused() {
    assert_settings_write(&[
        "S=/home/user; E=lud; cp /x/settings.json $S/.c$E/",
        "S=/home/user; E=lud; mv /x/settings.json $S/.c$E",
        "S=/home/user; E=lud; cp -t $S/.c$E/. /x/settings.json",
        "S=/home/user; E=lud; cp --target-directory=/home/user/.c$E /x/settings.json",
        "S=/home/user; E=lud; cp /x/*.json $S/.c$E/",
        "S=/home/user; E=lud; cp -r /x/. $S/.c$E/",
        "S=/home; U=user; E=lud; cp -r /x/.c$E $S/$U/.",
    ]);
    assert_accepted(&[
        "S=/home/user; E=lud; cp /x/notes.txt $S/.c$E/",
        "S=/home/user; E=lud; cp -r /x/. $S/.c$E/tmp/",
    ]);
}

#[test]
fn values_the_command_does_not_prove_are_refused() {
    assert_unverifiable(&[
        // Command substitution, input and positional parameters.
        "S=$(cat q); M=x; cp a $S/$M/b",
        "S=/srv/pad; for m in $(cat q); do cp a $S/$m/b; done",
        "S=/srv/pad; M=x; read S; cp a $S/$M/b",
        "S=/srv/pad; while read m; do cp a $S/$m/b; done",
        "S=/srv/pad; cp a $S/$1/b",
        "S=/srv/pad; cp a $S/$UNSET_NAME_3724/b",
        // Code the hook cannot see may reassign anything.
        "S=/srv/pad; M=x; eval \"$Q\"; cp a $S/$M/b",
        "S=/srv/pad; M=x; source env.sh; cp a $S/$M/b",
        "S=/srv/pad; M=x; . ./env.sh; echo x > $S/$M/b",
        "S=/srv/pad; M=x; $CMD; cp a $S/$M/b",
        "S=/srv/pad; M=x; printf -v S %s \"$Q\"; cp a $S/$M/b",
        "S=/srv/pad; M=x; mapfile S < q; cp a $S/$M/b",
        "S=/srv/pad; M=x; f() { S=/x; }; f; cp a $S/$M/b",
        "trap 'S=/x' DEBUG; S=/srv/pad; M=x; cp a $S/$M/b",
        "declare -n S=R; S=/srv/pad; M=x; cp a $S/$M/b",
        // Assignments that may not have run.
        "S=/srv/pad; M=x; if c; then S=/x; fi; cp a $S/$M/b",
        "S=/srv/pad; M=x; c && S=/x; cp a $S/$M/b",
        "S=/srv/pad; M=x; c || S=/x; cp a $S/$M/b",
        "S=/srv/pad; M=x; c || S=/x && cp a $S/$M/b",
        "S=$(cat q); M=x; (S=/srv/pad); cp a $S/$M/b",
        "S=$(cat q); M=x; S=/srv/pad & cp a $S/$M/b",
        "S=$(cat q); M=x; S=/srv/pad true; cp a $S/$M/b",
        "S=/srv/pad; M=x; while c; do cp a $S/$M/b; S=/x; done",
        "S=/srv/pad; for m in a b; do cp a $S/$m/b; c && continue; S=/x; done",
        "S=/srv/pad; for m in a b; do c && break; done; cp a $S/$m/b",
        // Unquoted values that split or glob.
        "S='/srv /home/user'; M=x; cp a $S/$M/b",
        "S='/home/user/.c*'; M=x; cp a $S/$M/b",
        "IFS=:; S=/srv:/home; M=x; cp a $S/$M/b",
        "cd sub; M=x; cp a $PWD/$M/b",
    ]);
}

#[test]
fn symlinks_into_the_settings_directory_are_refused() {
    let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let root = crate::path_norm::canonicalize_plain(home.path()).unwrap();
    std::fs::create_dir_all(root.join(".clud")).unwrap();
    std::fs::create_dir_all(root.join("pad")).unwrap();
    if crate::platform::gc_test_fs::symlink(root.join(".clud"), root.join("pad/link")).is_err() {
        return; // The host may not permit symlinks.
    }
    let root_text = crate::path_norm::display_slash(&root);
    let through =
        format!("S='{root_text}'; F=settings; for m in pad; do cp a $S/$m/link/$F.json; done");
    assert_eq!(reason_under(&root, &through).as_deref(), Some(REFUSAL));
    let beside =
        format!("S='{root_text}'; F=settings; for m in pad; do cp a $S/$m/other/$F.json; done");
    assert_eq!(reason_under(&root, &beside), None);
}

#[test]
fn read_only_mentions_beside_other_commands_are_accepted() {
    assert_accepted(&[
        // The reported command, reduced, then its original shape.
        "grep -rn x /home/user/.claude/settings.json; ls /home/user/.clud/worktrees; git remote -v",
        "grep -rn 'a b\\|c d' ci/hooks .claude /home/user/.claude/settings.json 2>/dev/null | head; \
         ls -d /home/user/dev/*/clud* /home/user/.clud/worktrees 2>/dev/null; \
         for d in $(ls -d /home/user/dev/*/clud* 2>/dev/null); do \
         echo \"$d $(git -C $d remote get-url origin 2>/dev/null)\"; \
         git -C $d grep -ln 'a b' 2>/dev/null | head; done",
        "grep -rn extra_roots crates; git remote -v",
    ]);
}

#[test]
fn read_only_mentions_that_can_reach_a_writer_are_refused() {
    assert_settings_write(&[
        // The protected file itself keeps counting.
        "grep x /home/user/.clud/settings.json; python w.py",
        // The text flows on through a pipe, a file, a capture or `$_`.
        "ls /home/user/.claude/settings.json | python w.py /home/user/.clud",
        "{ ls /home/user/.claude/settings.json | head; } | python w.py /home/user/.clud",
        "ls /home/user/.claude/settings.json > l; python w.py l /home/user/.clud",
        "exec > l; ls /home/user/.claude/settings.json; python w.py l /home/user/.clud",
        "command exec > l; ls /home/user/.claude/settings.json; python w.py l /home/user/.clud",
        "source e.sh; ls /home/user/.claude/settings.json; python w.py l /home/user/.clud",
        "python w.py $(ls /home/user/.claude/settings.json) /home/user/.clud",
        "ls /home/user/.claude/settings.json; python w.py \"$_\" /home/user/.clud",
        "ls /home/user/.claude/settings.json; python w.py \"${_}\" /home/user/.clud",
        "ls /home/user/.claude/settings.json | while read f; do python w.py $f /home/user/.clud | cat; done",
        // A writer that names both parts itself.
        "ls /x; python w.py /home/user/.clud settings.json",
        "echo extra_roots | python w.py",
    ]);
}

// aux-build:rusqlite.rs

extern crate rusqlite;

fn opens_in_for(keys: &[u32]) {
    for key in keys {
        let _ = rusqlite::Connection::open("state.sqlite3");
        let _ = rusqlite::open_handle("state.sqlite3");
        rusqlite::evict("state.sqlite3", *key);
    }
}

fn opens_in_while_and_loop(mut n: u32) {
    while n > 0 {
        let _ = rusqlite::open_handle("state.sqlite3");
        n -= 1;
    }
    loop {
        rusqlite::evict("state.sqlite3", 1);
        break;
    }
}

fn opens_in_iterator_closure(keys: &[u32]) {
    keys.iter().for_each(|key| {
        rusqlite::evict("state.sqlite3", *key);
    });
    let _: Vec<_> = keys
        .iter()
        .map(|_| rusqlite::open_handle("state.sqlite3"))
        .collect();
}

fn evict_one(key: u32) -> bool {
    rusqlite::evict("state.sqlite3", key)
}

fn evict_through_two_helpers(key: u32) -> bool {
    evict_one(key)
}

fn opens_through_local_helpers(keys: &[u32]) {
    for key in keys {
        evict_one(*key);
        evict_through_two_helpers(*key);
    }
}

fn open_with_question_mark() -> Result<rusqlite::Handle, ()> {
    let handle = rusqlite::open_handle("state.sqlite3")?;
    Ok(handle)
}

fn opens_behind_question_mark(keys: &[u32]) {
    for _ in keys {
        let _ = open_with_question_mark();
    }
}

fn main() {
    opens_behind_question_mark(&[1]);
    opens_through_local_helpers(&[1]);
    opens_in_for(&[1]);
    opens_in_while_and_loop(1);
    opens_in_iterator_closure(&[1]);
}

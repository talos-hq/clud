pub struct Connection;

impl Connection {
    pub fn open(_path: &str) -> Result<Connection, ()> {
        Ok(Connection)
    }
}

pub struct Handle {
    conn: Option<Connection>,
}

pub fn open_handle(_path: &str) -> Result<Handle, ()> {
    Ok(Handle {
        conn: Some(Connection),
    })
}

pub fn evict(_path: &str, _key: u32) -> bool {
    true
}

pub fn evict_in(_handle: &Handle, _key: u32) -> bool {
    true
}

impl Handle {
    pub fn take(&mut self) -> Option<Connection> {
        self.conn.take()
    }
}

pub fn scan(_root: &str) -> bool {
    scan_in("/proc", _root)
}

pub fn scan_in(_proc_root: &str, _dir: &str) -> bool {
    true
}

//! Desktop display availability probe for native approval windows on Unix.

pub fn graphics_available() -> bool {
    if !crate::platform::host::LINUX {
        return true;
    }
    let present = |name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.is_empty())
    };
    available_with(
        present("WAYLAND_DISPLAY") || present("WAYLAND_SOCKET"),
        present("DISPLAY"),
    )
}

fn available_with(wayland: bool, x11: bool) -> bool {
    wayland || x11
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_or_x11_enables_native_approval_window() {
        assert!(available_with(true, false));
        assert!(available_with(false, true));
        assert!(available_with(true, true));
    }

    #[test]
    fn headless_requests_fail_closed_without_display() {
        assert!(!available_with(false, false));
    }
}

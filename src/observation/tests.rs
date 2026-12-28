use super::*;

#[test]
fn captured_buffers_are_not_replaced_by_later_disk_contents() {
    let observer = Observer::new();
    observer.record(
        Query::entry(Path::new("."), "Cargo.toml"),
        Some(Path::new("Cargo.toml")),
        "not the disk buffer",
    );
    assert!(!observer.0.lock().unwrap().validate());
}

#[test]
fn contradictory_consumption_is_not_publishable() {
    let observer = Observer::new();
    let path = Path::new("Cargo.toml");
    observer.record(
        Query::entry(Path::new("."), "Cargo.toml"),
        Some(path),
        "first",
    );
    observer.record(
        Query::entry(Path::new("."), "Cargo.toml"),
        Some(path),
        "second",
    );
    assert!(!observer.0.lock().unwrap().consistent);
}

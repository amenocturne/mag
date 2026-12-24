use super::*;

fn message(path: &str) -> String {
    match check_source_path(path) {
        Err(MagError::Eval(message)) => message,
        other => panic!("{path} should be rejected, got {other:?}"),
    }
}

#[test]
fn a_source_path_names_a_mag_file() {
    for path in [
        "inspect.mag",
        "checks/inspect.mag",
        "a.b.mag",
        ".hidden/inspect.mag",
    ] {
        check_source_path(path).unwrap();
    }
}

#[test]
fn a_path_with_another_suffix_is_told_the_suffix() {
    for path in ["notes.txt", "mag", "inspect.mag.txt", "inspect.mag/", ""] {
        assert_eq!(
            message(path),
            format!("MAG source path must end in .mag: {path}")
        );
    }
}

#[test]
fn a_path_with_only_the_suffix_is_told_it_has_no_name() {
    for path in [".mag", "dir/.mag"] {
        assert_eq!(
            message(path),
            format!(
                "MAG source path must name a file, like inspect.mag; this one has no name before the extension: {path}"
            )
        );
    }
}

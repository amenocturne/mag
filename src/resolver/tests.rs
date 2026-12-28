use super::*;

#[test]
fn each_core_module_resolves_without_a_checkout() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib/core");
    for entry in std::fs::read_dir(core).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "mag") {
            continue;
        }
        let name = format!("core.{}", path.file_stem().unwrap().to_str().unwrap());
        let source = resolve_module(&[], &name).unwrap();
        assert_eq!(
            source.read().unwrap(),
            std::fs::read_to_string(path).unwrap(),
            "{name}"
        );
    }
}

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

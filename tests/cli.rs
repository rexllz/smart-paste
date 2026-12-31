use std::process::Command;

// No display or clipboard should be needed, even with a mistyped flag.
#[test]
fn informational_flags_do_not_connect_to_wayland() {
    for (args, ok) in [
        (vec!["--help"], true),
        (vec!["--version"], true),
        (vec!["--prnit"], false),
        (vec!["--print", "extra"], false),
        (vec!["shot", "--help"], true),
        (vec!["shot", "--aera"], false),
        (vec!["shto"], false),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_smart-paste"))
            .env_clear()
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{args:?}");
        let text = if ok { out.stdout } else { out.stderr };
        assert!(String::from_utf8(text).unwrap().contains("smart-paste"));
    }
}

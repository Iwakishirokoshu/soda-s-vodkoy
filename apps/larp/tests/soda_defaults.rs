use std::process::Command;

// Use a real child process to exercise startup without mutating the test runner's environment.
fn profile(overrides: &[(&str, &str)]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_larp"));
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("LARP_")
        {
            cmd.env_remove(name);
        }
    }
    let output = cmd
        .arg("config")
        .envs(overrides.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn direct_launch_uses_the_embedded_profile() {
    let output = profile(&[]);
    let settings = include_str!("../soda-defaults.env");
    for line in settings.lines() {
        assert!(output.lines().any(|entry| entry == line), "missing {line}");
    }
    for expected in [
        "LARP_DEFER_LISTS=1",
        "LARP_HEAP_DIRECT_OVERLAP=1",
        "LARP_SCATTER_DIRECT=1",
    ] {
        assert!(
            output.lines().any(|entry| entry == expected),
            "missing {expected}"
        );
    }
    assert!(
        !output
            .lines()
            .any(|entry| entry == "LARP_SCOPED_COPY_BARRIER=1")
    );
    assert!(
        output
            .lines()
            .any(|entry| entry == "LARP_PIPELINE_WAIT_MS=8")
    );
}

#[test]
fn explicit_zero_masks_and_wait_times_survive_startup() {
    let output = profile(&[
        ("LARP_OBJECT_DIRECT", "0"),
        ("LARP_HEAP_DIRECT_OVERLAP", "0"),
        ("LARP_SCATTER_DIRECT", "0"),
        ("LARP_IEEE_MUL", "0"),
        ("LARP_HOST_FLOAT", "5"),
        ("LARP_PIPELINE_WAIT_MS", "12"),
    ]);
    for setting in [
        "LARP_OBJECT_DIRECT=0",
        "LARP_HEAP_DIRECT_OVERLAP=0",
        "LARP_SCATTER_DIRECT=0",
        "LARP_IEEE_MUL=0",
        "LARP_HOST_FLOAT=5",
        "LARP_PIPELINE_WAIT_MS=12",
        "LARP_HEAP_DIRECT=1",
    ] {
        assert!(
            output.lines().any(|line| line == setting),
            "missing {setting}"
        );
    }
}

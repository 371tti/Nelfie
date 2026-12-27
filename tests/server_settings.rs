use anyhow::Result;
use std::{fs, process::Command};

#[test]
fn init_creates_isolated_settings_without_credentials_or_overwriting_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (server, name) in [
        (env!("CARGO_BIN_EXE_nelfie-bot"), "bot"),
        (env!("CARGO_BIN_EXE_nelfie-registry"), "registry"),
        (env!("CARGO_BIN_EXE_nelfie-official"), "official"),
    ] {
        let mut cmd = Command::new(server);
        cmd.current_dir(dir.path()).env_clear().arg("--init");
        assert!(cmd.output()?.status.success());
        let path = dir.path().join(format!("config/{name}.toml"));
        let edited = fs::read_to_string(&path)?.replace("127.0.0.1", "0.0.0.0");
        fs::write(&path, &edited)?;
        assert!(cmd.output()?.status.success());
        assert_eq!(fs::read_to_string(&path)?, edited);
        let invalid = format!("invalid_setting = true\n{edited}");
        fs::write(&path, &invalid)?;
        assert!(!cmd.output()?.status.success());
        assert_eq!(fs::read_to_string(&path)?, invalid);
    }
    assert!(!dir.path().join("data").exists());
    Ok(())
}

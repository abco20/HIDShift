use std::error::Error;
use std::path::Path;
use std::process::Command;

pub(super) const FLASH_SETTINGS: [&str; 4] = ["--flash-mode", "dio", "--flash-freq", "80mhz"];

pub(super) fn espflash_command(operation: &str, port: &Path) -> Command {
    let mut command = Command::new("espflash");
    command
        .args([operation, "--chip", "esp32s3", "--port"])
        .arg(port);
    command
}

pub(super) fn run_command(command: &mut Command, description: &str) -> Result<(), Box<dyn Error>> {
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{description} failed with {status}").into())
    }
}

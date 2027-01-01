use anyhow::{Context, Result, anyhow};
use std::fs;
use std::os::windows::process::CommandExt;
use std::process::Command;

const TASK_NAME: &str = "nvctl-apply-startup";
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn is_enabled() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Creates an elevated Windows Scheduled Task with TWO triggers:
/// 1. User logon (cold boot / sign-in)
/// 2. Wake from sleep/hibernate (Microsoft-Windows-Power-Troubleshooter Event ID 1)
pub fn enable(profile_name: &str) -> Result<String> {
    let exe = std::env::current_exe().context("Could not determine nvctl executable path")?;
    let exe_str = exe.to_string_lossy();
    let args = format!("profile apply {profile_name} --startup");

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Apply nvctl GPU profile on logon and wake from sleep</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
    <EventTrigger>
      <Enabled>true</Enabled>
      <Subscription>&lt;QueryList&gt;&lt;Query Id="0" Path="System"&gt;&lt;Select Path="System"&gt;*[System[Provider[@Name='Microsoft-Windows-Power-Troubleshooter'] and EventID=1]]&lt;/Select&gt;&lt;/Query&gt;&lt;/QueryList&gt;</Subscription>
    </EventTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT2M</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        xml_escape(&exe_str),
        xml_escape(&args)
    );

    // Encode as UTF-16LE with BOM (preferred by schtasks /XML)
    let mut utf16_bytes = Vec::with_capacity(2 + xml.len() * 2);
    utf16_bytes.extend_from_slice(&[0xFF, 0xFE]);
    for u in xml.encode_utf16() {
        utf16_bytes.extend_from_slice(&u.to_le_bytes());
    }

    let tmp_xml = std::env::temp_dir().join("nvctl-startup-task.xml");
    fs::write(&tmp_xml, &utf16_bytes).context("Failed to write temporary task XML")?;

    let out = Command::new("schtasks")
        .args([
            "/Create",
            "/TN",
            TASK_NAME,
            "/XML",
            &tmp_xml.to_string_lossy(),
            "/F",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("Failed to execute schtasks.exe")?;

    let _ = fs::remove_file(&tmp_xml);

    if out.status.success() {
        let _ = crate::fallback::clear_fallback();
        Ok(format!(
            "Scheduled task '{TASK_NAME}' enabled (logon + wake-from-sleep, elevated, auto-fallback protected)."
        ))
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(anyhow!(
            "Could not create startup task (run as Administrator): {detail}"
        ))
    }
}

pub fn disable() -> Result<String> {
    let out = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("Failed to execute schtasks.exe")?;

    if out.status.success() {
        Ok(format!("Removed startup scheduled task '{TASK_NAME}'."))
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(anyhow!(
            "Could not remove startup task (run as Administrator): {detail}"
        ))
    }
}

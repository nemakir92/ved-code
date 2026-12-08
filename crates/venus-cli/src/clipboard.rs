//! Read an image from the system clipboard into a temp PNG (for pasting screenshots).
//! Wayland (wl-paste), X11 (xclip), macOS (osascript), and WSL (the Windows clipboard via PowerShell).

use anyhow::{bail, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn out_path() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("venus-images");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!(
        "clip-{}.png",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    )))
}

fn have(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn png_ok(p: &PathBuf) -> bool {
    std::fs::read(p)
        .map(|b| b.len() > 8 && &b[..8] == b"\x89PNG\r\n\x1a\n")
        .unwrap_or(false)
}

fn is_wsl() -> bool {
    std::fs::read_to_string("/proc/version")
        .map(|v| v.to_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

/// Save the clipboard image to a file and return its path.
pub fn image() -> Result<PathBuf> {
    let p = out_path()?;
    if cfg!(target_os = "macos") {
        let script = format!(
            "set png to (the clipboard as «class PNGf»)\nset f to open for access POSIX file \"{}\" with write permission\nwrite png to f\nclose access f",
            p.display()
        );
        let ok = Command::new("osascript")
            .args(["-e", &script])
            .stderr(Stdio::null())
            .status()?
            .success();
        if ok && png_ok(&p) {
            return Ok(p);
        }
        bail!("the clipboard has no image");
    }
    if is_wsl() && have("powershell.exe") {
        let ps =
            "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; \
                  $i = [Windows.Forms.Clipboard]::GetImage(); if ($i -eq $null) { exit 3 }; \
                  $p = [IO.Path]::Combine([IO.Path]::GetTempPath(), 'venus-clip.png'); \
                  $i.Save($p, [Drawing.Imaging.ImageFormat]::Png); Write-Output $p";
        let o = Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", ps])
            .stderr(Stdio::null())
            .output()?;
        if o.status.success() {
            let win = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let unix = Command::new("wslpath").args(["-u", &win]).output()?;
            let src = PathBuf::from(String::from_utf8_lossy(&unix.stdout).trim());
            std::fs::copy(&src, &p)?;
            if png_ok(&p) {
                return Ok(p);
            }
        }
        bail!("the Windows clipboard has no image");
    }
    let tries: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    let mut tried = false;
    for (bin, args) in tries {
        if !have(bin) {
            continue;
        }
        tried = true;
        let o = Command::new(bin)
            .args(args)
            .stderr(Stdio::null())
            .output()?;
        if o.status.success() && o.stdout.len() > 8 {
            std::fs::write(&p, &o.stdout)?;
            if png_ok(&p) {
                return Ok(p);
            }
        }
    }
    if !tried {
        bail!("no clipboard tool found: install wl-clipboard (Wayland) or xclip (X11)");
    }
    bail!("the clipboard has no image")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn reads_png_from_wl_paste() {
        if super::is_wsl() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        // 1x1 PNG
        let png: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 15, 4,
            0, 9, 251, 3, 253, 227, 85, 242, 156, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        let img = d.path().join("i.png");
        std::fs::write(&img, png).unwrap();
        let fake = d.path().join("wl-paste");
        std::fs::write(&fake, format!("#!/bin/sh\ncat '{}'\n", img.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{old}", d.path().display()));
        let p = super::image().unwrap();
        std::env::set_var("PATH", old);
        assert_eq!(std::fs::read(p).unwrap(), png);
    }
}

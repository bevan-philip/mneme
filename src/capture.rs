//! Optional PNG output. Use a separate Chromium profile and ordinary
//! file URLs, without granting scripts unrestricted local file access.
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use url::Url;

use crate::cli::RenderArgs;
use crate::render::{RenderedCard, escape_attribute};

const WIDTH: usize = 480;
const HEIGHT: usize = 760;
const LABEL: usize = 32;

fn browser_path() -> Result<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(windows) {
        for root in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
            if let Some(dir) = std::env::var_os(root) {
                for exe in [
                    "Microsoft/Edge/Application/msedge.exe",
                    "Google/Chrome/Application/chrome.exe",
                ] {
                    paths.push(Path::new(&dir).join(exe));
                }
            }
        }
    } else if cfg!(target_os = "macos") {
        for name in ["Google Chrome", "Chromium", "Microsoft Edge"] {
            paths.push(PathBuf::from(format!(
                "/Applications/{name}.app/Contents/MacOS/{name}"
            )));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|p| p.is_absolute()) {
            for name in [
                "chromium",
                "chromium-browser",
                "google-chrome",
                "microsoft-edge",
                "msedge",
                "chrome",
            ] {
                paths.push(dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)));
            }
        }
    }
    paths
        .into_iter()
        .find(|p| p.is_file())
        .context("could not find Chromium, Chrome or Edge. Specify --browser PATH")
}

fn file_url(path: &Path) -> Result<Url> {
    Url::from_file_path(path).map_err(|_| anyhow::anyhow!("invalid file path: {}", path.display()))
}

// A separate viewport per card isolates its CSS and MathJax. The pages
// already have an absolute media base and absolute MathJax script paths.
fn sheet(theme: &str, cards: &[RenderedCard]) -> String {
    let mut html = format!(
        r#"<!doctype html><meta charset="utf-8"><style>
    body{{margin:0;display:grid;grid-template-columns:repeat({}, {WIDTH}px);background:#263241;color:white}}
    header{{font:14px/{LABEL}px system-ui;padding:0 12px}}
    strong{{float:right;color:#ffc675}}
    iframe{{display:block;border:0;width:{WIDTH}px;height:{HEIGHT}px}}
    </style><script>{}</script>"#,
        cards.len(),
        include_str!("sheet.js")
    );
    for side in ["front", "back"] {
        for card in cards {
            let name = &card.name;
            let page = if side == "front" {
                &card.front
            } else {
                &card.back
            };
            html.push_str(&format!(
                r#"<section><header>{name} / {side} / {theme}<strong></strong></header><iframe onload="inspectCard(this)" srcdoc="{}"></iframe></section>"#,
                escape_attribute(page)
            ));
        }
    }
    html
}

pub fn write_pngs(
    dir: &Path,
    theme: &str,
    cards: &[RenderedCard],
    args: &RenderArgs,
) -> Result<()> {
    let exe = match &args.browser {
        Some(path) => std::path::absolute(path)?,
        None => browser_path()?,
    };
    let scratch = tempfile::tempdir()?;
    let capture = |html: &Path, target: &Path, width, height| -> Result<()> {
        let png = scratch.path().join("capture.png");
        let mut cmd = Command::new(&exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = cmd
            .args([
                "--headless=new",
                "--disable-gpu",
                "--no-first-run",
                "--disable-background-networking",
                "--force-device-scale-factor=1",
                "--virtual-time-budget=5000",
                "--hide-scrollbars",
            ])
            .arg(format!(
                "--user-data-dir={}",
                scratch.path().join("profile").display()
            ))
            .arg(format!("--window-size={width},{height}"))
            .arg(format!("--screenshot={}", png.display()))
            .arg(file_url(html)?.as_str())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to run {}", exe.display()))?;
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "{} exited with {status}", exe.display());
                break;
            }
            if started.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("timed out capturing {}", html.display());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let bytes = fs::read(&png)
            .with_context(|| format!("browser produced no screenshot for {}", html.display()))?;
        ensure!(
            bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "invalid screenshot for {}",
            html.display()
        );
        fs::remove_file(&png)?;
        fs::write(target, bytes)?;
        println!("wrote {}", target.display());
        Ok(())
    };
    if args.screenshots {
        for card in cards {
            let name = &card.name;
            for side in ["front", "back"] {
                let path = dir.join(format!("{name}-{side}.html"));
                capture(&path, &path.with_extension("png"), WIDTH, HEIGHT)?;
            }
        }
    }
    if args.contact_sheet {
        for (i, group) in cards.chunks(3).enumerate() {
            let html = scratch.path().join("sheet.html");
            fs::write(&html, sheet(theme, group))?;
            capture(
                &html,
                &dir.join(format!("sheet-{}.png", i + 1)),
                WIDTH * group.len(),
                2 * (HEIGHT + LABEL),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn labels_and_isolates_cards_on_both_sides() {
        let card = |name: &str| RenderedCard {
            name: name.into(),
            front: "<div title=\"x\">a & b</div>".into(),
            back: "Answer".into(),
            warnings: vec![],
            needs_mathjax: false,
        };
        let html = sheet("night", &[card("note1-card2"), card("note3-card1")]);
        assert!(html.contains("note1-card2 / front / night"));
        assert!(html.contains("note3-card1 / back / night"));
        assert!(html.contains("&lt;div title=&quot;x&quot;>a &amp; b"));
        assert_eq!(html.matches("<iframe").count(), 4);
    }
}

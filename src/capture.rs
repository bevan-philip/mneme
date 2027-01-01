//! Optional PNG output. Use a separate Chromium profile and ordinary
//! file URLs, without granting scripts unrestricted local file access.
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;

use crate::browser::Browser;
use crate::browser::Page;
use crate::browser::Tab;
use crate::cli::RenderArgs;
use crate::render::{RenderedCard, escape_attribute};

const WIDTH: usize = 480;
const HEIGHT: usize = 760;
const LABEL: usize = 32;
/// More tabs than this compete for the browser's own threads.
const MAX_WORKERS: usize = 4;

/// The cards rendered in one theme, whose pages are already in `dir`.
pub struct RenderedTheme {
    pub dir: PathBuf,
    pub name: &'static str,
    pub cards: Vec<RenderedCard>,
}

struct Job {
    html: PathBuf,
    png: PathBuf,
    width: usize,
    height: usize,
}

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

// A separate viewport per card isolates its CSS and MathJax. The pages
// already have an absolute media base and absolute MathJax script paths.
fn sheet(theme: &str, cards: &[RenderedCard]) -> String {
    let mut html = format!(
        r#"<!doctype html><meta charset="utf-8"><style>
    body{{margin:0;display:grid;grid-template-columns:repeat({}, {WIDTH}px);background:#263241;color:white}}
    header{{font:14px/{LABEL}px system-ui;padding:0 12px}}
    strong{{float:right;color:#ffc675}}
    iframe{{display:block;border:0;width:{WIDTH}px;height:{HEIGHT}px;background:white}}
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

pub fn write_pngs(themes: &[RenderedTheme], args: &RenderArgs) -> Result<()> {
    let exe = match &args.browser {
        Some(path) => std::path::absolute(path)?,
        None => browser_path()?,
    };
    let scratch = tempfile::tempdir()?;
    // The pages of a group share a tab, as a card's sides do in Anki.
    let mut groups = vec![];
    for theme in themes {
        if args.screenshots {
            groups.extend(theme.cards.iter().map(|card| side_jobs(&theme.dir, card)));
        }
        if args.contact_sheet {
            for (i, cards) in theme.cards.chunks(3).enumerate() {
                let html = scratch
                    .path()
                    .join(format!("{}-sheet-{}.html", theme.name, i + 1));
                fs::write(&html, sheet(theme.name, cards))?;
                groups.push(vec![Job {
                    html,
                    png: theme.dir.join(format!("sheet-{}.png", i + 1)),
                    width: WIDTH * cards.len(),
                    height: 2 * (HEIGHT + LABEL),
                }]);
            }
        }
    }
    let browser = Browser::launch(&exe)?;
    let workers = std::thread::available_parallelism()
        .map_or(1, |cores| cores.get() / 2)
        .clamp(1, MAX_WORKERS);
    run_in_order(
        &groups,
        workers,
        || browser.open_tab(),
        |tab, group| capture_group(tab, group),
        |group| {
            for job in group {
                println!("wrote {}", job.png.display());
            }
        },
    )
}

fn side_jobs(dir: &Path, card: &RenderedCard) -> Vec<Job> {
    ["front", "back"]
        .map(|side| {
            let html = dir.join(format!("{}-{side}.html", card.name));
            Job {
                png: html.with_extension("png"),
                html,
                width: WIDTH,
                height: HEIGHT,
            }
        })
        .into()
}

fn capture_group(tab: &mut Tab, group: &[Job]) -> Result<()> {
    for job in group {
        let png = tab
            .capture(&Page {
                html: &job.html,
                width: job.width,
                height: job.height,
            })
            .with_context(|| format!("failed to capture {}", job.html.display()))?;
        fs::write(&job.png, png)
            .with_context(|| format!("failed to write {}", job.png.display()))?;
    }
    tab.clear_storage()
}

/// Run `work` on every item across `workers` threads, each with its own
/// `start`ed state, then `report` the successes in item order. The first
/// failure stops items not yet started.
fn run_in_order<T: Sync, W>(
    items: &[T],
    workers: usize,
    start: impl Fn() -> Result<W> + Sync,
    work: impl Fn(&mut W, &T) -> Result<()> + Sync,
    report: impl Fn(&T),
) -> Result<()> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(vec![]);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(|| {
                let mut state = None;
                while let i = next.fetch_add(1, Ordering::Relaxed)
                    && let Some(item) = items.get(i)
                {
                    let result = match &mut state {
                        Some(state) => work(state, item),
                        None => start().and_then(|new| work(state.insert(new), item)),
                    };
                    if result.is_err() {
                        next.store(items.len(), Ordering::Relaxed);
                    }
                    results.lock().unwrap().push((i, result));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    let mut outcome = Ok(());
    for (i, result) in results {
        match result {
            Ok(()) => report(&items[i]),
            Err(error) => outcome = outcome.and(Err(error)),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_cards_have_the_white_backdrop_of_a_standalone_page() {
        let html = sheet("light", &[]);
        let (_, iframe) = html.split_once("iframe{").unwrap();
        let (style, _) = iframe.split_once('}').unwrap();
        assert!(style.contains("background:white"));
    }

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

    #[test]
    fn a_failure_keeps_finished_work_and_stops_the_rest() {
        let reported = std::cell::RefCell::new(vec![]);
        let result = run_in_order(
            &[1, 2, 3, 4],
            1,
            || Ok(()),
            |_, &n| {
                anyhow::ensure!(n != 3, "item {n}");
                assert!(n < 3);
                Ok(())
            },
            |&n| reported.borrow_mut().push(n),
        );
        assert_eq!(result.unwrap_err().to_string(), "item 3");
        assert_eq!(*reported.borrow(), [1, 2]);
    }

    #[test]
    fn reports_in_item_order_whatever_finishes_first() {
        let reported = std::cell::RefCell::new(vec![]);
        let both_running = std::sync::Barrier::new(2);
        run_in_order(
            &[1, 2],
            2,
            || Ok(()),
            |_, _| {
                both_running.wait();
                Ok(())
            },
            |&n| reported.borrow_mut().push(n),
        )
        .unwrap();
        assert_eq!(*reported.borrow(), [1, 2]);
    }
}

use std::fs;
use std::path::Path;

use anki::collection::Collection;
use anyhow::Context;
use anyhow::Result;

use crate::capture::RenderedTheme;
use crate::cli::RenderArgs;
use crate::render;
use crate::vendor;

pub fn run(live: &mut Collection, collection_path: &Path, args: &RenderArgs) -> Result<()> {
    let input = args
        .input
        .as_deref()
        .map(|path| crate::sync::parse_blocks(&crate::read_text(path)?, false))
        .transpose()?;
    let scratch;
    let mut copy;
    let col = if args.create_deck {
        scratch = tempfile::tempdir()?;
        copy = crate::backup::snapshot(live, scratch.path())?;
        for note in input.as_deref().context("missing input")? {
            if let Some(name) = &note.deck
                && crate::cards::normal_deck_id(&mut copy, name)?.is_none()
            {
                copy.get_or_create_normal_deck(name)?;
            }
        }
        &mut copy
    } else {
        live
    };
    let templates = args
        .templates
        .as_deref()
        .map(|path| crate::notetypes::preview_notetype(col, &crate::read_text(path)?))
        .transpose()?;
    let media_dir = std::path::absolute(crate::paths::media_folder(collection_path))?;
    let root = std::path::absolute(&args.output_dir)?;
    let mathjax_dir = root.join("mathjax");
    let themes: &[bool] = if args.both_themes {
        &[false, true]
    } else {
        std::slice::from_ref(&args.night_mode)
    };
    let mut math_written = false;
    let mut rendered_themes = vec![];
    for &night_mode in themes {
        let theme = if night_mode { "night" } else { "light" };
        let output_dir = if args.both_themes {
            root.join(theme)
        } else {
            root.clone()
        };
        let options = render::PageOptions {
            media_dir: &media_dir,
            mathjax_dir: &mathjax_dir,
            night_mode,
        };
        let rendered = match &input {
            Some(notes) => render::render_blocks(col, notes, templates.as_ref(), &options)?,
            None => render::render_cards(col, &args.card_ids, templates.as_ref(), &options)?,
        };
        fs::create_dir_all(&output_dir)
            .with_context(|| format!("failed to create {}", output_dir.display()))?;
        for card in &rendered {
            for warning in &card.warnings {
                eprintln!("warning: {}: {warning}", card.name);
            }
            for (side, html) in [("front", &card.front), ("back", &card.back)] {
                let path = output_dir.join(format!("{}-{side}.html", card.name));
                fs::write(&path, html)
                    .with_context(|| format!("failed to write {}", path.display()))?;
                println!("wrote {}", path.display());
            }
        }
        if !math_written && rendered.iter().any(|card| card.needs_mathjax) {
            vendor::write_mathjax(&mathjax_dir)?;
            println!("wrote {}", mathjax_dir.display());
            math_written = true;
        }
        rendered_themes.push(RenderedTheme {
            dir: output_dir,
            name: theme,
            cards: rendered,
        });
    }
    if args.screenshots || args.contact_sheet {
        crate::capture::write_pngs(&rendered_themes, args)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{CardsCommand, Cli, Command};
    use clap::Parser;

    #[test]
    fn temporary_deck_in_both_themes() {
        let dir = tempfile::tempdir().unwrap();
        let mut col = anki::collection::CollectionBuilder::default()
            .build()
            .unwrap();
        let mut nt = (*col.get_notetype_by_name("Basic").unwrap().unwrap()).clone();
        nt.templates[0].config.q_format = "{{Deck}} {{Subdeck}} {{Front}}".into();
        col.update_notetype(&mut nt, false).unwrap();
        let path = dir.path().join("cards.md");
        fs::write(
            &path,
            "# deck: New::Chapter\n# notetype: Basic\n## Front\nTest\n\n## Back\nAnswer",
        )
        .unwrap();
        let cli = Cli::try_parse_from([
            "mneme-anki",
            "cards",
            "render",
            "--input",
            path.to_str().unwrap(),
            "--output-dir",
            dir.path().to_str().unwrap(),
            "--create-deck",
            "--both-themes",
        ])
        .unwrap();
        assert!(!cli.command.writes_collection());
        let Command::Cards {
            command: CardsCommand::Render(args),
        } = cli.command
        else {
            panic!()
        };
        run(&mut col, &dir.path().join("collection.anki2"), &args).unwrap();
        for theme in ["light", "night"] {
            let html =
                fs::read_to_string(dir.path().join(theme).join("note1-card1-front.html")).unwrap();
            assert!(html.contains("New::Chapter Chapter Test"));
            assert_eq!(
                html.contains("<html class=\"night-mode\">"),
                theme == "night"
            );
        }
        assert!(col.get_deck_id("New").unwrap().is_none());
    }
}

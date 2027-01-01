mod ankiweb;
mod backup;
mod card_info;
mod card_state;
mod cards;
mod change_notetype;
mod cli;
mod decks;
mod integrity;
mod media;
mod notetypes;
mod paths;
mod prefs;
mod profile;
mod render;
mod scheduling;
mod store;
mod sync;
mod sync_file;
mod vendor;

use std::io::Read as _;
use std::io::Write as _;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;

use cli::CardsCommand;
use cli::Cli;
use cli::Command;
use cli::DecksCommand;
use cli::MediaCommand;
use cli::NotetypesCommand;
use cli::ProfileCommand;

fn main() -> Result<()> {
    let cli = Cli::parse();
    let anki2_root = cli
        .anki2_root
        .clone()
        .or_else(paths::default_anki2_root)
        .context(
            "could not determine the Anki2 data directory for this platform; pass --anki2-root",
        )?;
    let requested_profile = cli.profile.as_deref().map(std::path::Path::as_os_str);
    let writes = cli.command.writes_collection();

    match cli.command {
        Command::Profile {
            command: ProfileCommand::List,
        } => {
            let profiles = profile::discover_profiles(&anki2_root)?;
            if profiles.is_empty() {
                println!("no profiles found under {}", anki2_root.display());
            } else {
                for name in profiles {
                    println!("{}", name.to_string_lossy());
                }
            }
        }
        Command::Backup => {
            let profile_name = profile::resolve_profile(&anki2_root, requested_profile)?;
            let collection_path = paths::collection_path(&anki2_root, &profile_name);
            with_collection(&collection_path, writes, |col| {
                let backup = backup::backup_collection(col, &collection_path)?;
                println!(
                    "backed up {} to {}",
                    collection_path.display(),
                    backup.dir.display()
                );
                if !backup.damage.is_empty() {
                    eprintln!(
                        "warning: the collection is damaged, and so is this backup (older ones were all kept):\n{}",
                        integrity::describe(&backup.damage)
                    );
                }
                Ok(())
            })?;
        }
        Command::Sync => {
            let profile_name = profile::resolve_profile(&anki2_root, requested_profile)?;
            let collection_path = paths::collection_path(&anki2_root, &profile_name);
            // Read the login before touching the collection, so a profile
            // that was never logged in fails without a pointless backup.
            let prefs = prefs::read_sync_prefs(&anki2_root, &profile_name)?;
            let auth = prefs::sync_auth(&prefs)?;
            with_collection(&collection_path, writes, |col| {
                backup::backup_collection(col, &collection_path)?;
                if let Some(user) = &prefs.sync_user {
                    println!("syncing as {user}");
                }
                let output = ankiweb::normal_sync(col, auth.clone())?;
                print!("{}", ankiweb::describe_sync(&output)?);
                if prefs.media_syncing_enabled() {
                    // Use the server chosen by collection sync for this run, without
                    // writing desktop's pickled preferences.
                    let mut auth = auth;
                    if let Some(endpoint) = output.new_endpoint {
                        auth.endpoint = Some(endpoint.parse().context("invalid sync redirect")?);
                    }
                    ankiweb::sync_media(col, auth)?;
                    println!("synced media");
                } else {
                    println!("media not synced (turned off in this profile's preferences)");
                }
                Ok(())
            })?;
        }
        Command::Decks { command } => {
            let profile_name = profile::resolve_profile(&anki2_root, requested_profile)?;
            let collection_path = paths::collection_path(&anki2_root, &profile_name);
            with_collection(&collection_path, writes, |col| {
                match command {
                    DecksCommand::List => {
                        print!("{}", decks::list_decks(col)?);
                    }
                    DecksCommand::Add { name } => {
                        let deck_id = decks::add_deck(col, &name)?;
                        println!("created deck {name} ({deck_id})");
                    }
                    DecksCommand::Delete { name, backup } => {
                        let deck_id = decks::resolve_deck(col, &name)?;
                        backup_if(backup, col, &collection_path)?;
                        let deleted = decks::delete_deck(col, deck_id)?;
                        println!("{}", decks::describe_deletion(&deleted));
                    }
                }
                Ok(())
            })?;
        }
        Command::Notetypes { command } => {
            let profile_name = profile::resolve_profile(&anki2_root, requested_profile)?;
            let collection_path = paths::collection_path(&anki2_root, &profile_name);
            with_collection(&collection_path, writes, |col| {
                match command {
                    NotetypesCommand::List => {
                        print!("{}", notetypes::list_notetypes(col)?);
                    }
                    NotetypesCommand::Show { name, full, output } => {
                        emit(&notetypes::show_notetype(col, &name, full)?, output)?;
                    }
                    NotetypesCommand::Edit { name, input } => {
                        let text = read_text(&input)?;
                        match notetypes::edit_notetype(col, &name, &text)? {
                            notetypes::EditOutcome::Updated => println!("updated notetype {name}"),
                            notetypes::EditOutcome::Unchanged => {
                                println!("notetype {name} unchanged")
                            }
                        }
                    }
                    NotetypesCommand::Add { name, from, input } => {
                        let text = input.as_deref().map(read_text).transpose()?;
                        let (id, name) =
                            notetypes::add_notetype(col, &name, &from, text.as_deref())?;
                        println!("created notetype {name} ({id})");
                    }
                    NotetypesCommand::Delete { name, backup } => {
                        let notetype_id = notetypes::resolve_for_delete(col, &name)?;
                        backup_if(backup, col, &collection_path)?;
                        let deleted = notetypes::delete_notetype(col, notetype_id)?;
                        println!("{}", notetypes::describe_deletion(&deleted));
                    }
                }
                Ok(())
            })?;
        }
        Command::Media { command } => {
            let profile_name = profile::resolve_profile(&anki2_root, requested_profile)?;
            let collection_path = paths::collection_path(&anki2_root, &profile_name);
            with_collection(&collection_path, writes, |col| {
                match command {
                    MediaCommand::Add { files } => {
                        for (stored, reference) in media::add_files(col, &files)? {
                            println!("{stored}\t{reference}");
                        }
                    }
                    MediaCommand::Check { delete_unused } => {
                        let report = media::check(col)?;
                        print!("{}", media::describe_check(&report));
                        if delete_unused && !report.unused.is_empty() {
                            media::trash(col, &report.unused)?;
                            println!(
                                "moved {} unused file(s) to Anki's media trash",
                                report.unused.len()
                            );
                        }
                    }
                    MediaCommand::RestoreTrash => {
                        media::restore_trash(col)?;
                        println!("restored the media trash");
                    }
                }
                Ok(())
            })?;
        }
        Command::Cards { command } => {
            let profile_name = profile::resolve_profile(&anki2_root, requested_profile)?;
            let collection_path = paths::collection_path(&anki2_root, &profile_name);
            with_collection(&collection_path, writes, |col| {
                run_cards_command(col, &collection_path, command)
            })?;
        }
    }

    Ok(())
}

/// Read a text file the way an editor would show it: a BOM is honoured
/// (UTF-8, or UTF-16 as Windows PowerShell 5.1 writes) and stripped, and
/// CRLF becomes LF, so nothing past here deals with either.
fn read_text(path: &std::path::Path) -> Result<String> {
    let bytes =
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    decode_text(&bytes).with_context(|| format!("failed to read {}", path.display()))
}

fn decode_text(bytes: &[u8]) -> Result<String> {
    Ok(decode_preserving_lines(bytes)?.replace("\r\n", "\n"))
}

fn decode_preserving_lines(bytes: &[u8]) -> Result<String> {
    let mut text = String::new();
    // `utf8_passthru` keeps invalid UTF-8 an error instead of U+FFFD.
    encoding_rs_io::DecodeReaderBytesBuilder::new()
        .utf8_passthru(true)
        .strip_bom(true)
        .build(bytes)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// Print `text`, or write it to `output` byte for byte (shell redirection
/// can re-encode it).
fn emit(text: &str, output: Option<std::path::PathBuf>) -> Result<()> {
    match output {
        Some(path) => {
            std::fs::write(&path, text)
                .with_context(|| format!("failed to write {}", path.display()))?;
            println!("wrote {}", path.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn run_cards_command(
    col: &mut anki::collection::Collection,
    collection_path: &std::path::Path,
    command: CardsCommand,
) -> Result<()> {
    match command {
        CardsCommand::List { search } => {
            let listing = cards::list_cards(col, search.as_deref().unwrap_or(""))?;
            print!("{listing}");
        }
        CardsCommand::Show { card_id, output } => {
            emit(&cards::show(col, card_id)?, output)?;
        }
        CardsCommand::Export { cards, output } => {
            let ids = card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
            let text = cards::export(col, &ids)?;
            if let Some(path) = output {
                // Don't overwrite a previous export that may contain pending edits.
                let mut temp = tempfile::NamedTempFile::new_in(
                    path.parent().context("missing output directory")?,
                )?;
                temp.write_all(text.as_bytes())?;
                temp.persist_noclobber(&path)
                    .with_context(|| format!("failed to create {}", path.display()))?;
                println!("wrote {}", path.display());
            } else {
                print!("{text}");
            }
        }
        CardsCommand::Edit { card_id, input } => {
            let text = read_text(&input)?;
            let duplicate_of = cards::edit(col, card_id, &text)?;
            println!("updated card {card_id}");
            warn_duplicates("", &duplicate_of);
        }
        CardsCommand::Add {
            notetype,
            deck,
            fields,
            input,
            refuse_duplicates,
            allow_missing_cloze,
        } => {
            let options = cards::AddOptions {
                refuse_duplicates,
                allow_missing_cloze,
            };
            if let Some(path) = input {
                let text = read_text(&path)?;
                let parsed_notes = cards::parse_note_files_for_add(&text)?;
                let outcomes = cards::add_many(col, &notetype, &deck, &parsed_notes, options)?;

                let mut failed = 0;
                for (idx, outcome) in outcomes.iter().enumerate() {
                    match outcome {
                        cards::NoteOutcome::Added {
                            note_id,
                            card_count,
                            duplicate_of,
                        } => {
                            println!(
                                "note {}: added as {note_id} ({card_count} card(s))",
                                idx + 1
                            );
                            warn_duplicates(&format!("note {}: ", idx + 1), duplicate_of);
                        }
                        cards::NoteOutcome::Failed { error } => {
                            failed += 1;
                            println!("note {}: failed: {error}", idx + 1);
                        }
                    }
                }
                if failed > 0 {
                    anyhow::bail!("{failed} of {} note(s) failed to add", outcomes.len());
                }
            } else if !fields.is_empty() {
                let fields = cards::parse_field_args(&fields)?;
                let added = cards::add(col, &notetype, &deck, &fields, &[], options)?;
                println!(
                    "added note {} ({} card(s))",
                    added.note_id, added.card_count
                );
                warn_duplicates("", &added.duplicate_of);
            } else {
                anyhow::bail!("provide either --field NAME=VALUE or --input FILE");
            }
        }
        CardsCommand::Sync {
            input,
            create_deck,
            no_write_ids,
            refuse_duplicates,
            allow_missing_cloze,
        } => {
            let options = cards::AddOptions {
                refuse_duplicates,
                allow_missing_cloze,
            };
            let outcomes = sync_file::run(col, &input, create_deck, !no_write_ids, options)?;

            let (mut added, mut updated, mut unchanged, mut failed) = (0, 0, 0, 0);
            for (idx, outcome) in outcomes.iter().enumerate() {
                match outcome {
                    sync::SyncOutcome::Added {
                        note_id,
                        card_count,
                        duplicate_of,
                    } => {
                        added += 1;
                        println!(
                            "note {}: added as {note_id} ({card_count} card(s))",
                            idx + 1
                        );
                        warn_duplicates(&format!("note {}: ", idx + 1), duplicate_of);
                    }
                    sync::SyncOutcome::Updated {
                        note_id,
                        duplicate_of,
                    } => {
                        updated += 1;
                        println!("note {}: updated {note_id}", idx + 1);
                        warn_duplicates(&format!("note {}: ", idx + 1), duplicate_of);
                    }
                    sync::SyncOutcome::Unchanged { .. } => unchanged += 1,
                    sync::SyncOutcome::Failed { error } => {
                        failed += 1;
                        println!("note {}: failed: {error}", idx + 1);
                    }
                }
            }
            println!("{added} added, {updated} updated, {unchanged} unchanged, {failed} failed");

            if added > 0 && !no_write_ids {
                println!("wrote {added} new note id(s) to {}", input.display());
            }
            if failed > 0 {
                anyhow::bail!("{failed} of {} note(s) failed to sync", outcomes.len());
            }
        }
        CardsCommand::Render {
            card_ids,
            input,
            templates,
            output_dir,
            night_mode,
        } => {
            let templates = templates
                .as_deref()
                .map(|path| notetypes::preview_notetype(col, &read_text(path)?))
                .transpose()?;
            let media_dir = std::path::absolute(paths::media_folder(collection_path))?;
            let output_dir = std::path::absolute(&output_dir)?;
            let mathjax_dir = output_dir.join("mathjax");
            let options = render::PageOptions {
                media_dir: &media_dir,
                mathjax_dir: &mathjax_dir,
                night_mode,
            };
            let rendered = match input {
                Some(path) => {
                    render::render_notes(col, &read_text(&path)?, templates.as_ref(), &options)?
                }
                None => render::render_cards(col, &card_ids, templates.as_ref(), &options)?,
            };
            std::fs::create_dir_all(&output_dir)
                .with_context(|| format!("failed to create {}", output_dir.display()))?;
            for card in &rendered {
                for warning in &card.warnings {
                    eprintln!("warning: {}: {warning}", card.name);
                }
                for (side, html) in [("front", &card.front), ("back", &card.back)] {
                    let path = output_dir.join(format!("{}-{side}.html", card.name));
                    std::fs::write(&path, html)
                        .with_context(|| format!("failed to write {}", path.display()))?;
                    println!("wrote {}", path.display());
                }
            }
            if rendered.iter().any(|card| card.needs_mathjax) {
                vendor::write_mathjax(&mathjax_dir)?;
                println!("wrote {}", mathjax_dir.display());
            }
        }
        CardsCommand::Info(cards) => {
            let card_ids =
                card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
            print!("{}", card_info::card_info(col, &card_ids)?);
        }
        CardsCommand::Suspend(cards) => {
            change_card_state(col, &cards, card_state::StateChange::Suspend)?
        }
        CardsCommand::Unsuspend(cards) => {
            change_card_state(col, &cards, card_state::StateChange::Unsuspend)?
        }
        CardsCommand::Bury(cards) => change_card_state(col, &cards, card_state::StateChange::Bury)?,
        CardsCommand::Unbury(cards) => {
            change_card_state(col, &cards, card_state::StateChange::Unbury)?
        }
        CardsCommand::Delete { cards, backup } => {
            let card_ids =
                card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
            if card_ids.is_empty() {
                println!("no cards matched; nothing deleted");
                return Ok(());
            }
            backup_if(backup, col, collection_path)?;
            let deleted = cards::delete(col, &card_ids)?;
            println!("{}", cards::describe_deletion(&deleted));
        }
        CardsCommand::ChangeNotetype {
            cards,
            to,
            fields,
            allow_dropped_fields,
            allow_deleted_cards,
            confirm,
        } => {
            let overrides = cards::parse_field_args(&fields)?;
            let card_ids =
                card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
            if card_ids.is_empty() {
                println!("no cards matched; nothing changed");
                return Ok(());
            }
            let plan = change_notetype::plan(col, &card_ids, &to, &overrides)?;
            print!("{}", change_notetype::describe(&plan));
            if let Some(warning) = change_notetype::blank_warning(&plan) {
                eprintln!("warning: {warning}");
            }
            let allow = change_notetype::Allow {
                dropped_fields: allow_dropped_fields,
                deleted_cards: allow_deleted_cards,
            };
            change_notetype::check(&plan, allow)?;
            if !confirm {
                println!(
                    "nothing changed yet; pass --confirm to go ahead. This forces a one-way full \
                     sync, so run `sync` first if you use AnkiWeb"
                );
                return Ok(());
            }
            backup_if(true, col, collection_path)?;
            change_notetype::apply(col, &plan)?;
            println!("{}", change_notetype::describe_applied(&plan));
        }
        CardsCommand::SetDue { days, cards } => {
            let card_ids =
                card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
            scheduling::set_due(col, &card_ids, &days)?;
            println!("set the due date of {} card(s)", card_ids.len());
        }
        CardsCommand::Forget {
            cards,
            restore_position,
            reset_counts,
        } => {
            let card_ids =
                card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
            let options = scheduling::Forget {
                restore_position,
                reset_counts,
            };
            scheduling::forget(col, &card_ids, options)?;
            println!("reset {} card(s) to new", card_ids.len());
        }
        CardsCommand::Reposition {
            cards,
            start,
            step,
            randomize,
            shift,
        } => {
            let card_ids = card_state::resolve_cards_sorted(
                col,
                &cards.card_ids,
                cards.search.as_deref(),
                scheduling::QUEUE_ORDER,
            )?;
            let options = scheduling::Reposition {
                start,
                step,
                randomize,
                shift,
            };
            let moved = scheduling::reposition(col, &card_ids, options)?;
            println!("{}", scheduling::describe_reposition(moved, card_ids.len()));
        }
        CardsCommand::Flag { flag, cards } => {
            let flag = card_state::parse_flag(&flag)?;
            change_card_state(col, &cards, card_state::StateChange::Flag(flag))?;
        }
    }
    Ok(())
}

/// Warn, after `prefix`, that a note duplicates `duplicate_of` (if any).
fn warn_duplicates(prefix: &str, duplicate_of: &[i64]) {
    if !duplicate_of.is_empty() {
        eprintln!(
            "warning: {prefix}{}",
            cards::describe_duplicates(duplicate_of)
        );
    }
}

/// Back up the collection when `backup` is set, as the `backup` command
/// does.
fn backup_if(
    backup: bool,
    col: &mut anki::collection::Collection,
    collection_path: &std::path::Path,
) -> Result<()> {
    if backup {
        let backup = backup::backup_collection(col, collection_path)?;
        println!("backed up to {}", backup.dir.display());
    }
    Ok(())
}

fn change_card_state(
    col: &mut anki::collection::Collection,
    cards: &cli::CardSelection,
    change: card_state::StateChange,
) -> Result<()> {
    let card_ids = card_state::resolve_cards(col, &cards.card_ids, cards.search.as_deref())?;
    let changed = card_state::apply(col, &card_ids, change)?;
    println!("{}", card_state::describe(change, changed, card_ids.len()));
    Ok(())
}

/// Open the collection for one command, guarding it if the command `writes`.
fn with_collection(
    collection_path: &std::path::Path,
    writes: bool,
    run: impl FnOnce(&mut anki::collection::Collection) -> Result<()>,
) -> Result<()> {
    let mut col = store::open_collection(collection_path).map_err(open_error_to_anyhow)?;
    if writes {
        integrity::guard_writes(&mut col, run)
    } else {
        run(&mut col)
    }
}

fn open_error_to_anyhow(err: store::OpenError) -> anyhow::Error {
    match err {
        store::OpenError::Locked => {
            anyhow::anyhow!("Anki's collection is locked; please close Anki Desktop and try again")
        }
        store::OpenError::LeftoverWal(wal) => anyhow::anyhow!(
            "{} exists, so Anki is open, or Anki or mneme-anki was killed while using the \
             collection. Please close Anki Desktop and try again; if it wasn't running, open and \
             close it once to recover the collection",
            wal.display()
        ),
        store::OpenError::Other(err) => {
            anyhow::Error::from(err).context("failed to open collection")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_validates_selection_before_writing_and_never_clobbers_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let mut col = anki::collection::CollectionBuilder::default()
            .build()
            .unwrap();
        let text = "# notetype: Basic\n# deck: Default\n## Front\nhola\n\n## Back\nhello";
        let notes = sync::parse_sync_file(text).unwrap();
        sync::sync(&mut col, &notes, false, Default::default()).unwrap();
        let id = col
            .search_cards("", anki::search::SortMode::NoOrder)
            .unwrap()[0]
            .to_string();
        let mut export = |args: &[&str]| -> Result<()> {
            let cli = Cli::try_parse_from(
                ["mneme-anki", "cards", "export"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .chain(["--output", path.to_str().unwrap()]),
            )?;
            assert_eq!(cli.command.writes_collection(), args.contains(&"--search"));
            let Command::Cards { command } = cli.command else {
                unreachable!()
            };
            run_cards_command(&mut col, dir.path(), command)
        };
        assert!(export(&[&id, "123"]).is_err());
        assert!(export(&["--search", "front:missing"]).is_err());
        assert!(!path.exists());
        export(&["--search", "front:hola"]).unwrap();
        assert!(read_text(&path).unwrap().contains("## Front\nhola"));
        std::fs::write(&path, "pending edits").unwrap();
        assert!(export(&[&id]).is_err());
        assert_eq!(read_text(&path).unwrap(), "pending edits");
    }

    #[test]
    fn decodes_boms_and_crlf_to_plain_lf_text() {
        let utf16le: Vec<u8> = "\u{FEFF}a\r\nb\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        for bytes in [&b"a\r\nb\n"[..], b"\xEF\xBB\xBFa\nb\n", &utf16le] {
            assert_eq!(decode_text(bytes).unwrap(), "a\nb\n");
        }
        assert!(decode_text(b"\xEF\xBB\xBFa\xFF").is_err());
    }
}

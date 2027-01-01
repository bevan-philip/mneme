use std::path::PathBuf;

use clap::Args;
use clap::Parser;
use clap::Subcommand;

#[derive(Parser)]
#[command(
    name = "mneme-anki",
    about = "A CLI for directly editing your Anki collection"
)]
pub struct Cli {
    /// Anki profile to use. Defaults to the only profile found on disk; if
    /// there are several, one must be named explicitly. Typed as a raw path
    /// component (not `String`) so a non-UTF-8 profile directory name can
    /// still be targeted exactly.
    #[arg(long, global = true)]
    pub profile: Option<PathBuf>,

    /// Override the Anki2 data root (defaults to the platform's Anki2
    /// folder, e.g. ~/.local/share/Anki2 on Linux).
    #[arg(long, global = true)]
    pub anki2_root: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Discover Anki profiles on this machine
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Inspect decks in the collection
    Decks {
        #[command(subcommand)]
        command: DecksCommand,
    },
    /// Inspect notetypes, and add or restyle them
    Notetypes {
        #[command(subcommand)]
        command: NotetypesCommand,
    },
    /// Read and write cards (and the notes behind them)
    Cards {
        #[command(subcommand)]
        command: CardsCommand,
    },
    /// Add files to the collection's media folder, and check it
    Media {
        #[command(subcommand)]
        command: MediaCommand,
    },
    /// Copy the collection file to a scratch backup location
    Backup,
    /// Two-way sync with AnkiWeb, using the login Anki desktop saved for
    /// this profile. Backs up first, and stops without changing anything if
    /// AnkiWeb asks for a one-way full sync. Then syncs media, as desktop
    /// does, unless this profile has media syncing turned off.
    Sync,
}

impl Command {
    /// Whether this command can modify `collection.anki2` (the media folder
    /// and its database are separate).
    pub fn writes_collection(&self) -> bool {
        match self {
            Command::Profile { .. } | Command::Backup => false,
            Command::Sync => true,
            Command::Decks { command } => match command {
                DecksCommand::List => false,
                DecksCommand::Add { .. } | DecksCommand::Delete { .. } => true,
            },
            Command::Notetypes { command } => match command {
                NotetypesCommand::List | NotetypesCommand::Show { .. } => false,
                NotetypesCommand::Edit { .. }
                | NotetypesCommand::Add { .. }
                | NotetypesCommand::Delete { .. } => true,
            },
            Command::Media { command } => match command {
                MediaCommand::Add { .. } | MediaCommand::RestoreTrash => false,
                // Renaming a file updates the notes using it.
                MediaCommand::Check { .. } => true,
            },
            Command::Cards { command } => match command {
                CardsCommand::Show { .. } | CardsCommand::Render(_) | CardsCommand::Check(_) => {
                    false
                }
                CardsCommand::Sync { dry_run, .. } => !dry_run,
                // Searching can unbury yesterday's cards (`card_state::rollover`).
                CardsCommand::List { .. } => true,
                CardsCommand::Info(cards) | CardsCommand::Export { cards, .. } => {
                    cards.search.is_some()
                }
                CardsCommand::Edit { .. }
                | CardsCommand::Add { .. }
                | CardsCommand::Suspend(_)
                | CardsCommand::Unsuspend(_)
                | CardsCommand::Bury(_)
                | CardsCommand::Unbury(_)
                | CardsCommand::Delete { .. }
                | CardsCommand::ChangeNotetype { .. }
                | CardsCommand::SetDue { .. }
                | CardsCommand::Forget { .. }
                | CardsCommand::Reposition { .. }
                | CardsCommand::Flag { .. } => true,
            },
        }
    }
}

#[derive(Subcommand)]
pub enum MediaCommand {
    /// Add files to the media folder, as Anki's editor does when you attach
    /// one. Prints a line per file: the name it was stored under (renamed if
    /// a different file already has that name), a tab, and the text that
    /// uses it in a note field (`<img src=...>` or `[sound:...]`)
    Add {
        /// Files to add
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Check the media folder against the notes that use it, like Anki's
    /// Tools > Check Media: reports missing and unused files. Like desktop's,
    /// it can rename files with invalid names and update the notes using them
    Check {
        /// Move the unused files to Anki's media trash, like Check Media's
        /// Delete Unused (`media restore-trash` puts them back)
        #[arg(long)]
        delete_unused: bool,
    },
    /// Put back every file in Anki's media trash, like Check Media's
    /// Restore Deleted
    RestoreTrash,
}

#[derive(Subcommand)]
pub enum ProfileCommand {
    /// List Anki profiles found on this machine
    List,
}

#[derive(Subcommand)]
pub enum DecksCommand {
    /// List all decks in the collection
    List,
    /// Create a new deck, including any missing `::`-nested parents
    Add {
        /// Deck name, e.g. "Spanish::Vocab::Week3"
        name: String,
    },
    /// Delete a deck, its child decks, and every card in them, like Anki's
    /// deck browser (cards in a filtered deck go back to their home deck
    /// instead)
    Delete {
        /// Deck name, as printed by `decks list` with `::` between levels
        name: String,
        /// Back up the collection first, as the `backup` command does
        #[arg(long)]
        backup: bool,
    },
}

#[derive(Subcommand)]
pub enum NotetypesCommand {
    /// List all notetypes in the collection, by name and id
    List,
    /// Show a notetype's field names (in the order `cards add`/the
    /// note-file format expect) and template names
    Show {
        /// Notetype name, as printed by `notetypes list`
        name: String,
        /// Also print each template's front/back HTML and the CSS
        #[arg(long)]
        full: bool,
        /// Write to this file instead of stdout, byte for byte (shell
        /// redirection can re-encode it, e.g. as UTF-16 in Windows
        /// PowerShell 5.1)
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Replace a notetype's card templates (front/back HTML) and CSS from a
    /// file in `show --full` format. Its field and template lists must match
    /// the notetype's exactly: changing either forces a one-way full sync,
    /// so that stays in Anki desktop
    Edit {
        /// Notetype name, as printed by `notetypes list`
        name: String,
        /// File to read, as written by `notetypes show --full`
        #[arg(long)]
        input: PathBuf,
    },
    /// Create a notetype by cloning an existing one, like Anki's Manage Note
    /// Types → Add → Clone, optionally with templates and CSS from a file
    Add {
        /// Name for the new notetype; must not already exist
        name: String,
        /// Existing notetype to clone
        #[arg(long)]
        from: String,
        /// Apply templates and CSS from this file (`show --full` format of
        /// the `--from` notetype, same rules as `edit`)
        #[arg(long)]
        input: Option<PathBuf>,
    },
    /// Delete a notetype and every note (and card) using it, like Anki's
    /// Manage Note Types → Delete. This is a schema change: the next sync
    /// must be a one-way full sync, which `sync` won't do, so sync from Anki
    /// desktop afterwards and choose to upload
    Delete {
        /// Notetype name, as printed by `notetypes list`
        name: String,
        /// Back up the collection first, as the `backup` command does
        #[arg(long)]
        backup: bool,
    },
}

#[derive(Subcommand)]
pub enum CardsCommand {
    /// List cards, one per line, optionally filtered by an Anki search
    /// query (e.g. `deck:Spanish tag:verb`)
    List {
        /// Anki search query; matches every card when omitted
        search: Option<String>,
        /// Comma-separated columns in output order. Modified is the card's
        /// last modification time in Unix seconds. Queue and flag are Anki numbers.
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            default_value = "id,deck,notetype,question"
        )]
        columns: Vec<Column>,
        /// Print a JSON array of objects instead of tab-separated rows
        #[arg(long)]
        json: bool,
    },
    /// Dump a card's underlying note as an editable text file, since a
    /// card's content is really its note's fields (raw HTML) rendered
    /// through a template
    Show {
        /// Card id, as printed by `cards list`
        card_id: i64,
        /// Write to this file instead of stdout, handy for editing HTML
        /// fields in a text editor before feeding the file to `cards edit`
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Export the selected cards' notes for batch editing. Each note appears
    /// once, in note id order, with its # nid, notetype, tags and HTML fields.
    /// Preview edits with `cards render --input` and apply with `cards sync
    /// --input`. Deck headers are omitted so siblings can stay in different decks
    Export {
        #[command(flatten)]
        cards: CardSelection,
        /// Write to a new UTF-8 file instead of stdout
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Apply a note file (from `cards show`) back to a card
    Edit {
        /// Card id, as printed by `cards list`
        card_id: i64,
        /// File to read the edited note content from
        #[arg(long)]
        input: PathBuf,
    },
    /// Add a new note (and its generated cards). New notes need a nonempty
    /// first field. Cloze notes need a deletion unless explicitly confirmed
    Add {
        /// Notetype to use, e.g. "Basic"
        #[arg(long)]
        notetype: String,
        /// Normal (not filtered) deck to place the new cards in
        #[arg(long)]
        deck: String,
        /// A field value as NAME=VALUE; repeat once per notetype field, in
        /// the notetype's own order. Mutually exclusive with --input
        #[arg(long = "field", value_name = "NAME=VALUE", conflicts_with = "input")]
        fields: Vec<String>,
        /// Read one or more notes (fields and tags) from a file in the same
        /// format as `cards show`, instead of passing --field repeatedly.
        /// Multiple notes are separated by a line containing exactly `---`,
        /// preceded by a blank line (or at the very start of the file);
        /// every note is validated up front (unknown field names, a
        /// mismatched `# notetype:` header) before any are added, so an
        /// invalid batch adds none of it. Each note is then added and
        /// reported on independently.
        #[arg(long)]
        input: Option<PathBuf>,
        /// Refuse a note whose first field matches an existing note of the
        /// same notetype, instead of adding it with a warning as Anki's Add
        /// dialog does
        #[arg(long)]
        refuse_duplicates: bool,
        /// Confirm adding new cloze notes without a deletion, as in Anki's Add dialog
        #[arg(long)]
        allow_missing_cloze: bool,
    },
    /// Add or update notes from a note file, making the file the source of
    /// truth. Each note block may carry `# notetype:`, `# deck:` and
    /// `# tags:` headers (later blocks inherit any the first block sets) and
    /// a `# nid:` header: blocks with a nid update that note, blocks without
    /// one are added and get their new nid written back into the file.
    /// New notes require a deck. Existing notes keep their cards in place
    /// if no deck is specified or inherited, as in `cards export` files.
    /// Each nid must be unique. The file is validated before writing, then
    /// each note is synced independently. Notes removed from the file are
    /// left alone in Anki.
    Sync {
        #[command(flatten)]
        file: SyncInput,
        /// Don't write new note ids back into the file. Running again will
        /// try to add those notes again
        #[arg(long)]
        no_write_ids: bool,
        /// Simulate the sync on a temporary collection and report changes.
        /// Neither the collection nor the input file is updated
        #[arg(long)]
        dry_run: bool,
    },
    /// Validate a note file and preview the changes (same as cards sync --dry-run)
    Check(SyncInput),
    /// Render cards to HTML the way Anki's card previewer shows them: one
    /// `<name>-front.html` and one `<name>-back.html` per card, each a
    /// standalone page with the notetype's CSS, media linked from the
    /// collection's media folder, and play buttons for audio. Nothing in the
    /// collection is changed. Pages with math (`\(` or `\[`) typeset it with
    /// a bundled MathJax, written to `<output-dir>/mathjax/`
    Render(RenderArgs),
    /// Show cards' scheduling and review history, like Anki's Card Info
    Info(CardSelection),
    /// Suspend cards, like Anki's browser
    Suspend(CardSelection),
    /// Unsuspend suspended cards (buried cards stay buried)
    Unsuspend(CardSelection),
    /// Bury cards until the next day, like Anki's manual bury (suspended
    /// cards are left suspended)
    Bury(CardSelection),
    /// Unbury buried cards (suspended cards stay suspended)
    Unbury(CardSelection),
    /// Delete the notes behind these cards, with every card of those
    /// notes, like Anki's browser does
    Delete {
        #[command(flatten)]
        cards: CardSelection,
        /// Back up the collection first, as the `backup` command does
        #[arg(long)]
        backup: bool,
    },
    /// Move the notes behind these cards, with every card of those notes, to
    /// another notetype, like the browser's Change Note Type. Prints what
    /// would change, and changes nothing without --confirm. Backs up first.
    /// This is a schema change: the next sync must be a one-way full sync,
    /// which `sync` won't do, so `sync` before, and sync from Anki desktop
    /// afterwards and choose to upload
    ChangeNotetype {
        #[command(flatten)]
        cards: CardSelection,
        /// Notetype to move the notes to, as printed by `notetypes list`
        #[arg(long)]
        to: String,
        /// Fill the new notetype's field NEW from the old field OLD, or leave
        /// it empty with `NEW=`; repeatable. Other fields keep Anki's default:
        /// the old field of the same name, else the next unused one
        #[arg(long = "field", value_name = "NEW=OLD")]
        fields: Vec<String>,
        /// Go ahead even if an old field with content isn't used by any new
        /// one, losing that content
        #[arg(long)]
        allow_dropped_fields: bool,
        /// Go ahead even if cards would be deleted, losing their scheduling
        #[arg(long)]
        allow_deleted_cards: bool,
        /// Make the change, instead of only printing it
        #[arg(long)]
        confirm: bool,
    },
    /// Make cards due in DAYS from today, like the browser's Set Due Date:
    /// new cards become review cards
    SetDue {
        /// Anki's syntax: `0` is today, `1` tomorrow, `3-7` a random day in
        /// that range; a trailing `!` also sets the interval to match
        days: String,
        #[command(flatten)]
        cards: CardSelection,
    },
    /// Turn cards back into new cards, like the browser's Reset ("Forget")
    Forget {
        #[command(flatten)]
        cards: CardSelection,
        /// Put each card back at its original position in the new queue,
        /// where known, instead of the end
        #[arg(long)]
        restore_position: bool,
        /// Also reset the cards' review and lapse counts
        #[arg(long)]
        reset_counts: bool,
    },
    /// Move new cards to a position in the new-card queue, like the
    /// browser's Reposition. Cards that aren't new are left alone. Anki
    /// remembers --randomize and --shift as its Reposition dialog defaults
    Reposition {
        #[command(flatten)]
        cards: CardSelection,
        /// Position to give the first card (0 to 1000000, as desktop's dialog
        /// allows)
        #[arg(long, value_parser = clap::value_parser!(u32).range(0..=1_000_000))]
        start: u32,
        /// How far apart consecutive cards are placed (1 to 10000, as
        /// desktop's dialog allows)
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        step: u32,
        /// Place the cards in random order, instead of the order the card
        /// ids are given in, or a search's cards in their current queue order
        #[arg(long)]
        randomize: bool,
        /// Move the new cards already at or after --start along to make room
        #[arg(long)]
        shift: bool,
    },
    /// Set or clear cards' flag
    Flag {
        /// 0-7, or a flag name: none, red, orange, green, blue, pink,
        /// turquoise, purple (0/none clears the flag)
        flag: String,
        #[command(flatten)]
        cards: CardSelection,
    },
}

/// Which cards a command applies to. To act on every card of a note, use
/// `--search nid:NOTE_ID`.
#[derive(Args)]
pub struct CardSelection {
    /// Card ids, as printed by `cards list`
    #[arg(required_unless_present = "search")]
    pub card_ids: Vec<i64>,
    /// Act on every card matching this Anki search query instead (e.g.
    /// `deck:Spanish tag:leech`)
    #[arg(long, conflicts_with = "card_ids")]
    pub search: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Column {
    Id,
    Nid,
    Deck,
    Notetype,
    Question,
    Modified,
    Flag,
    Queue,
}

#[derive(Args)]
pub struct SyncInput {
    /// Note file to sync (same format as cards add --input)
    #[arg(long)]
    pub input: PathBuf,
    /// Create missing decks (only on the temporary collection when previewing)
    #[arg(long)]
    pub create_deck: bool,
    /// Refuse new duplicates. Edited notes are only warned about
    #[arg(long)]
    pub refuse_duplicates: bool,
    /// Confirm adding new cloze notes without a deletion, as in Anki's Add dialog
    #[arg(long)]
    pub allow_missing_cloze: bool,
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("png").args(["screenshots","contact_sheet"]).multiple(true)))]
pub struct RenderArgs {
    /// Card ids, as printed by `cards list`
    #[arg(required_unless_present = "input")]
    pub card_ids: Vec<i64>,
    /// Render the cards the notes in this note file (as `cards show`,
    /// `cards add --input` or `cards sync` read) would have, without
    /// adding or changing anything. Blocks with a `# nid:` render as
    /// that note would after the edit
    #[arg(long, conflicts_with = "card_ids")]
    pub input: Option<PathBuf>,
    /// Render through the templates and CSS in this file (`notetypes
    /// show --full` format, same rules as `notetypes edit`) instead of
    /// the stored ones, without changing the notetype
    #[arg(long)]
    pub templates: Option<PathBuf>,
    /// Directory to write the HTML files into, created if missing
    #[arg(long)]
    pub output_dir: PathBuf,
    /// Render as desktop's dark theme shows cards: the `nightMode`
    /// classes card CSS can style, and Anki's dark colours
    #[arg(long)]
    pub night_mode: bool,

    /// Allow missing decks in --input by creating them on a temporary copy only
    #[arg(long, requires = "input", conflicts_with = "card_ids")]
    pub create_deck: bool,
    /// Write both light and night subdirectories
    #[arg(long, conflicts_with = "night_mode")]
    pub both_themes: bool,
    /// Capture each side at 480x760 as a PNG in headless Chromium. Only preview trusted cards
    #[arg(long)]
    pub screenshots: bool,
    /// Capture labelled PNG grids of fronts and backs in headless Chromium.
    /// Labels warn about viewport overflow, missing images and math errors.
    /// Only preview trusted cards
    #[arg(long)]
    pub contact_sheet: bool,
    /// Path to Chrome, Chromium or Edge for PNG capture
    #[arg(long, requires = "png")]
    pub browser: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_sync_declares_a_collection_write() {
        for (command, flags, write) in [
            ("sync", vec![], true),
            ("sync", vec!["--dry-run"], false),
            ("check", vec![], false),
        ] {
            let cli = Cli::try_parse_from(
                [
                    "mneme-anki",
                    "cards",
                    command,
                    "--input",
                    "notes.md",
                    "--refuse-duplicates",
                    "--create-deck",
                ]
                .into_iter()
                .chain(flags),
            )
            .unwrap();
            assert_eq!(cli.command.writes_collection(), write);
        }
    }

    #[test]
    fn validates_render_options_before_opening_the_collection() {
        let parse = |flags: &[&str]| {
            Cli::try_parse_from(
                [
                    "mneme-anki",
                    "cards",
                    "render",
                    "--output-dir",
                    "out",
                    "123",
                ]
                .into_iter()
                .chain(flags.iter().copied()),
            )
        };
        assert!(parse(&["--browser", "chrome"]).is_err());
        assert!(parse(&["--create-deck"]).is_err());
        assert!(parse(&["--both-themes", "--night-mode"]).is_err());
        assert!(
            parse(&[
                "--browser",
                "chrome",
                "--contact-sheet",
                "--screenshots",
                "--both-themes"
            ])
            .is_ok()
        );
    }
}

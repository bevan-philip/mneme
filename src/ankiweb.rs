use anki::collection::Collection;
use anki::error::AnkiError;
use anki::prelude::I18n;
use anki::sync::collection::normal::SyncActionRequired;
use anki::sync::collection::normal::SyncOutput;
use anki::sync::login::SyncAuth;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

/// Two-way merge sync with AnkiWeb (or whichever server `auth` points at),
/// exactly as desktop's Sync button does when no full sync is needed.
/// rslib runs it in one transaction and rolls back on any error.
pub fn normal_sync(col: &mut Collection, auth: SyncAuth) -> Result<SyncOutput> {
    let (runtime, client) = runtime_and_client()?;
    runtime
        .block_on(col.normal_sync(auth, client))
        .map_err(|err| sync_error("sync", &err))
}

/// Sync the media folder with AnkiWeb, as desktop does after a collection
/// sync: rslib's `sync_media`, which uploads and downloads changed files.
/// Desktop's backend forwards the collection sync's private media USN.
/// Like standalone desktop media sync, pass None to ask the server instead.
/// https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/backend/sync.rs#L384-L390
/// https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/backend/sync.rs#L99-L103
/// https://github.com/ankitects/anki/blob/90581f54fce86ecf869154df404fcfe4fda46e4c/rslib/src/sync/media/syncer.rs#L64-L70
pub fn sync_media(col: &mut Collection, auth: SyncAuth) -> Result<()> {
    let (runtime, client) = runtime_and_client()?;
    let sync = col
        .media()?
        .sync_media(col.new_progress_handler(), auth, client, None);
    runtime
        .block_on(sync)
        .map_err(|err| sync_error("media sync", &err))
}

fn runtime_and_client() -> Result<(tokio::runtime::Runtime, reqwest::Client)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime for syncing")?;
    // http1 only, matching desktop's client (nginx doesn't proxy http2).
    let client = reqwest::Client::builder()
        .http1_only()
        .build()
        .context("failed to build the HTTP client for syncing")?;
    Ok((runtime, client))
}

/// rslib's `Display` for sync errors is just the variant name; its
/// `message` gives the same text desktop shows (e.g. a wrong login).
fn sync_error(what: &str, err: &AnkiError) -> anyhow::Error {
    anyhow::anyhow!("{what} failed: {}", err.message(&I18n::template_only()))
}

/// Describe a finished sync for the user, or error if the server needs a
/// one-way full sync instead: picking a direction can throw away either
/// side's changes, so that's left to desktop's own prompt for now.
pub fn describe_sync(output: &SyncOutput) -> Result<String> {
    match output.required {
        SyncActionRequired::NoChanges => {}
        SyncActionRequired::FullSyncRequired {
            upload_ok,
            download_ok,
        } => {
            let options = match (upload_ok, download_ok) {
                (true, true) => "upload or download",
                (true, false) => "upload",
                (false, true) => "download",
                (false, false) => "full sync",
            };
            bail!(
                "AnkiWeb needs a one-way full sync ({options}), which this CLI doesn't do; \
                 sync from Anki desktop and choose a direction there. Nothing was changed."
            );
        }
        SyncActionRequired::NormalSyncRequired => {
            bail!("sync ended without merging changes; try again")
        }
    }
    let mut out = String::from("synced with AnkiWeb\n");
    if !output.server_message.is_empty() {
        out.push_str(&format!(
            "message from AnkiWeb: {}\n",
            output.server_message
        ));
    }
    if let Some(endpoint) = &output.new_endpoint {
        // Desktop would save this to prefs21.db; we only read that file, but
        // desktop gets the same redirect on its own next sync.
        out.push_str(&format!(
            "note: AnkiWeb redirected this account to {endpoint}\n"
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::path::Path;
    use std::process::Child;
    use std::process::Command;
    use std::process::Stdio;

    use anki::collection::CollectionBuilder;
    use anki::sync::http_server::SimpleServer;
    use anki::sync::http_server::SyncServerConfig;
    use anki::sync::http_server::default_ip_header;

    use super::*;
    use crate::cards;
    use crate::prefs::SyncPrefs;
    use crate::prefs::sync_auth;

    /// rslib's sync server derives this host key from `user:pass`.
    const HKEY: &str = "b2619aa1529dfdc4248e6edbf3c1b2a2b014cf6d";

    // rslib reads its user list from the environment. Run the server in a
    // child so tests don't mutate process-wide state, even when run in parallel.
    struct Server(Child);

    impl Drop for Server {
        fn drop(&mut self) {
            // wait() closes stdin, telling the server to stop.
            let _ = self.0.wait();
        }
    }

    fn start_server(base_folder: &Path) -> (Server, String) {
        let mut server = Server(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ankiweb::tests::sync_server",
                    "--ignored",
                    "--nocapture",
                ])
                .env("MNEME_TEST_SERVER", base_folder)
                .env("SYNC_USER1", "user:pass")
                .env_remove("SYNC_USER2")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let endpoint = BufReader::new(server.0.stdout.as_mut().unwrap())
            .lines()
            .map(Result::unwrap)
            .find(|line| line.starts_with("http://127.0.0.1:"))
            .expect("sync server exited before announcing its endpoint");
        (server, endpoint)
    }

    #[test]
    #[ignore = "launched in a child process by start_server"]
    fn sync_server() {
        let Some(base_folder) = std::env::var_os("MNEME_TEST_SERVER") else {
            return;
        };
        let config = SyncServerConfig {
            host: "127.0.0.1".parse().unwrap(),
            port: 0,
            base_folder: base_folder.into(),
            ip_header: default_ip_header(),
        };
        block_on(async {
            let (addr, server) = SimpleServer::make_server(config).await.unwrap();
            tokio::spawn(server);
            println!("\nhttp://{addr}/");
            tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()))
                .await
                .unwrap()
                .unwrap();
        });
    }

    fn auth(endpoint: &str) -> SyncAuth {
        sync_auth(&SyncPrefs {
            sync_key: Some(HKEY.into()),
            current_sync_url: Some(endpoint.into()),
            ..Default::default()
        })
        .unwrap()
    }

    fn add_basic_note(col: &mut Collection, front: &str) {
        let fields = vec![
            ("Front".to_string(), front.to_string()),
            ("Back".to_string(), "back".to_string()),
        ];
        cards::add(col, "Basic", "Default", &fields, &[], Default::default()).unwrap();
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn media_sync_uploads_desktops_unsynced_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let (_server, endpoint) = start_server(&dir.path().join("server"));
        let path = dir.path().join("collection.anki2");
        let media = dir.path().join("collection.media");
        let mut desktop = CollectionBuilder::new(&path)
            .set_media_paths(media.clone(), dir.path().join("collection.media.db2"))
            .build()
            .unwrap();
        crate::media::add_file(&mut desktop, "cat.png", b"old").unwrap();
        sync_media(&mut desktop, auth(&endpoint)).unwrap();
        crate::media::trash(&mut desktop, &["cat.png".into()]).unwrap();
        crate::media::add_file(&mut desktop, "cat.png", b"new").unwrap();
        drop(desktop);

        // With a separate media DB the CLI replays the old server version,
        // overwriting the unsynced file instead of uploading the replacement.
        let mut cli = crate::store::open_collection(&path).unwrap();
        sync_media(&mut cli, auth(&endpoint)).unwrap();
        assert_eq!(std::fs::read(media.join("cat.png")).unwrap(), b"new");

        let mut other = crate::store::open_collection(&dir.path().join("other.anki2")).unwrap();
        sync_media(&mut other, auth(&endpoint)).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("other.media/cat.png")).unwrap(),
            b"new"
        );
    }

    #[test]
    fn normal_sync_pushes_local_changes_to_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let (_server, endpoint) = start_server(&dir.path().join("server"));
        let local_path = dir.path().join("local.anki2");

        // A first sync against an empty server can only be a full one, which
        // we refuse to pick a direction for.
        let mut col = CollectionBuilder::new(&local_path).build().unwrap();
        add_basic_note(&mut col, "one");
        let output = normal_sync(&mut col, auth(&endpoint)).unwrap();
        assert!(describe_sync(&output).is_err());

        // Seed the server the way desktop would, then make a change that a
        // normal sync has to carry up.
        block_on(col.full_upload(auth(&endpoint), reqwest::Client::new())).unwrap();
        let mut col = CollectionBuilder::new(&local_path).build().unwrap();
        add_basic_note(&mut col, "two");
        let output = normal_sync(&mut col, auth(&endpoint)).unwrap();
        assert!(describe_sync(&output).is_ok());

        // A fresh download of the server's copy now has both notes.
        let other_path = dir.path().join("other.anki2");
        let other = CollectionBuilder::new(&other_path).build().unwrap();
        block_on(other.full_download(auth(&endpoint), reqwest::Client::new())).unwrap();
        let mut other = CollectionBuilder::new(&other_path).build().unwrap();
        assert_eq!(other.search_notes_unordered("").unwrap().len(), 2);
    }
}

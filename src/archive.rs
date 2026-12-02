//! Turning one chat into a self-contained archive folder, and the index that lists them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use crate::chunks::{self, Record};
use crate::error::{Error, Result};
use crate::media;
use crate::msgstore::{Chat, ChatStat, Message};
use crate::progress::Bar;
use crate::report::Report;
use crate::source::Store;

const INDEX_HTML: &str = include_str!("assets/index.html");
const APP_JS: &str = include_str!("assets/app.js");
const APP_CSS: &str = include_str!("assets/app.css");

pub struct Clock {
    pub tz: jiff::tz::TimeZone,
    pub name: String,
}

impl Clock {
    /// The zone this machine is set to. jiff reads it the way each platform keeps it (the `TZ`
    /// variable, `/etc/localtime`, the Windows registry) and falls back to UTC, so a Windows build
    /// renders local time too.
    pub fn system() -> Self {
        let tz = jiff::tz::TimeZone::system();
        // An IANA name when the zone has one, the offset otherwise: either way it is what the times
        // in the archive show, and what the manifest records for a later reader.
        let name = tz
            .iana_name()
            .map(str::to_string)
            .unwrap_or_else(|| tz.to_offset(jiff::Timestamp::now()).to_string());
        Clock { tz, name }
    }

    /// The zone the user named with `-t`, so an archive is not tied to the machine that built it.
    pub fn named(name: &str) -> Result<Self> {
        let tz = jiff::tz::TimeZone::get(name).map_err(|_| {
            Error::input(format!(
                "unknown time zone {name}: use a name like Europe/Rome\nOn a machine with a zone table, `ls /usr/share/zoneinfo` lists the names."
            ))
        })?;
        Ok(Clock {
            tz,
            name: name.to_string(),
        })
    }

    /// The wall clock with its explicit offset, rendered once and never recomputed by a viewer.
    pub fn local(&self, epoch_ms: i64) -> String {
        let moment =
            jiff::Timestamp::from_millisecond(epoch_ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        moment
            .to_zoned_datetime(self.tz.clone())
            .strftime("%Y-%m-%d %H:%M:%S %:z")
            .to_string()
    }
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub archive: PathBuf,
    pub name: String,
    pub messages: usize,
    pub media: usize,
    pub missing: usize,
    pub failures: Vec<String>,
    pub failure_count: usize,
    pub bytes: u64,
    pub first_ts: i64,
    pub last_ts: i64,
    pub people: usize,
    pub empty: bool,
}

struct Prepared {
    row: Option<Value>,
    failure: Option<String>,
}

/// Everything a chat build needs from its surroundings, so the call stays readable.
pub struct BuildContext<'a> {
    pub out_root: &'a Path,
    pub clock: &'a Clock,
    pub app_version: &'a str,
    pub jobs: usize,
    pub report: &'a Report,
}

const BATCH: usize = 256;
const FAILURE_SAMPLES: usize = 20;

pub fn build_chat(
    store: &dyn Store,
    stat: &ChatStat,
    context: &BuildContext<'_>,
    bar_label: &str,
) -> Result<Summary> {
    let clock = context.clock;
    let chat = &stat.chat;
    let archive = context.out_root.join(archive_name(chat, stat, clock));
    // The build writes into a hidden sibling and takes the archive's name only when it is complete:
    // a failed rebuild leaves the copy the user already had, whole.
    let staging = Staging::start(context.out_root, &archive)?;
    let target = staging.path().to_path_buf();

    let mut summary = Summary {
        archive: archive.clone(),
        name: chat.name.clone(),
        messages: 0,
        media: 0,
        missing: 0,
        failures: Vec::new(),
        failure_count: 0,
        bytes: 0,
        first_ts: 0,
        last_ts: 0,
        people: 0,
        empty: false,
    };
    let bar = Arc::new(Mutex::new(
        context.report.bar(bar_label, stat.media_count as usize),
    ));
    let data = target.join("data");
    let mut writer = chunks::Writer::new(&data, chunks::MAX_RECORDS)?;
    let mut people: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut batch: Vec<Message> = Vec::with_capacity(BATCH);

    let outcome = store.each_message(chat, &mut |message| {
        batch.push(message);
        if batch.len() >= BATCH {
            flush(
                &mut batch,
                &mut writer,
                &mut summary,
                &mut people,
                &mut keep,
                context,
                &target,
                &bar,
            )?;
        }
        Ok(())
    });
    outcome?;
    flush(
        &mut batch,
        &mut writer,
        &mut summary,
        &mut people,
        &mut keep,
        context,
        &target,
        &bar,
    )?;
    if let Ok(mut bar) = bar.lock() {
        bar.close();
    }

    if summary.messages == 0 {
        // A chat whose messages were deleted on the phone must not keep its old folder: it would
        // still show a conversation the user no longer has.
        remove_chat_folders(context.out_root, chat);
        summary.empty = true;
        return Ok(summary);
    }
    summary.people = people.len();

    let manifest = json!({
        "title": chat.name,
        "is_group": chat.is_group,
        "tz": clock.name,
        "tzdata": tzdata_version(),
        "source_app_version": context.app_version,
        "builder": format!("wexport {}", env!("CARGO_PKG_VERSION")),
        "built": jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string(),
        "media": summary.media,
        "missing": summary.missing,
        "messages": summary.messages,
        "people": summary.people + if chat.is_group { 1 } else { 0 },
        "first": stamp(clock, summary.first_ts),
        "last": stamp(clock, summary.last_ts),
    });
    writer.finish(manifest)?;
    std::fs::write(target.join("index.html"), INDEX_HTML)?;
    std::fs::write(target.join("app.js"), APP_JS)?;
    std::fs::write(target.join("app.css"), APP_CSS)?;
    write_readme(&target, &summary, clock, context.app_version)?;
    prune(&target, &keep)?;
    summary.bytes = tree_bytes(&target);

    // The previous copy of this chat goes only now, and the finished build takes its name.
    remove_chat_folders(context.out_root, chat);
    std::fs::rename(staging.path(), &archive)?;
    staging.commit();
    Ok(summary)
}

/// The folder a build writes into. Dropped without `commit`, it takes itself away, so an interrupted
/// or failed build leaves neither a half-written archive nor a stray folder.
struct Staging {
    path: PathBuf,
    keep: bool,
}

impl Staging {
    fn start(out_root: &Path, archive: &Path) -> Result<Self> {
        let name = archive
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("archive");
        let path = out_root.join(format!(".{name}.building-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)?;
        Ok(Staging { path, keep: false })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn commit(mut self) {
        self.keep = true;
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Remove every folder of this chat, whatever date the previous build gave it.
fn remove_chat_folders(out_root: &Path, chat: &Chat) {
    let previous = format!("-{}", slug(chat));
    if let Ok(entries) = std::fs::read_dir(out_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let same_chat = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.ends_with(&previous))
                .unwrap_or(false);
            if same_chat && path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// Media for one batch, then the records for that batch. Memory is the batch, not the chat.
#[allow(clippy::too_many_arguments)]
fn flush(
    batch: &mut Vec<Message>,
    writer: &mut chunks::Writer<'_>,
    summary: &mut Summary,
    people: &mut std::collections::HashSet<String>,
    keep: &mut std::collections::HashSet<String>,
    context: &BuildContext<'_>,
    target: &Path,
    bar: &Arc<Mutex<Bar>>,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let prepared = prepare_media(batch, target, context.jobs, bar)?;
    for message in batch.drain(..) {
        let result = prepared.get(&message.id);
        if let Some(Prepared { row, failure }) = result {
            if let Some(row) = row {
                summary.media += 1;
                if row.get("mi").and_then(Value::as_i64).unwrap_or(0) != 0 {
                    summary.missing += 1;
                }
                for key in ["p", "th"] {
                    if let Some(value) = row.get(key).and_then(Value::as_str) {
                        keep.insert(value.to_string());
                    }
                }
            }
            if let Some(failure) = failure {
                summary.failure_count += 1;
                if summary.failures.len() < FAILURE_SAMPLES {
                    summary.failures.push(failure.clone());
                }
            }
        }
        if summary.messages == 0 {
            summary.first_ts = message.ts;
        }
        summary.last_ts = message.ts;
        if let Some(sender) = &message.sender {
            people.insert(sender.clone());
        }
        summary.messages += 1;
        let stamp = context.clock.local(message.ts);
        writer.push(Record {
            month: stamp.chars().take(7).collect(),
            ts: message.ts,
            value: record(
                &message,
                &stamp,
                result.and_then(|prepared| prepared.row.clone()),
            ),
        })?;
    }
    Ok(())
}

fn prepare_media(
    messages: &[Message],
    archive: &Path,
    jobs: usize,
    bar: &Arc<Mutex<Bar>>,
) -> Result<HashMap<i64, Prepared>> {
    let with_media: Vec<&Message> = messages
        .iter()
        .filter(|message| message.media.is_some())
        .collect();
    if with_media.is_empty() {
        return Ok(HashMap::new());
    }
    let workers = jobs.clamp(1, 8).min(with_media.len());
    let chunk_size = with_media.len().div_ceil(workers);
    let mut collected: HashMap<i64, Prepared> = HashMap::new();
    let mut worker_failed = false;

    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for slice in with_media.chunks(chunk_size) {
            let bar = Arc::clone(bar);
            handles.push(scope.spawn(move || {
                let mut out: Vec<(i64, Prepared)> = Vec::new();
                for message in slice {
                    let media = message.media.as_ref().expect("filtered by media");
                    out.push((message.id, one_media(message.id, media, archive, &bar)));
                }
                out
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(results) => collected.extend(results),
                // A panicking worker would otherwise drop its files without a word.
                Err(_) => worker_failed = true,
            }
        }
    });
    if worker_failed {
        return Err(Error::input(
            "a media worker stopped unexpectedly; nothing was written for this chat",
        ));
    }
    Ok(collected)
}

fn one_media(
    id: i64,
    media_item: &crate::msgstore::Media,
    archive: &Path,
    bar: &Arc<Mutex<Bar>>,
) -> Prepared {
    let mut row = Map::new();
    if let Some(name) = Path::new(&media_item.rel_path)
        .file_name()
        .and_then(|value| value.to_str())
    {
        row.insert("nm".into(), json!(name));
    }
    if let Some(mime) = &media_item.mime {
        row.insert("mt".into(), json!(mime));
    }

    let Some(source) = media_item.source.as_deref() else {
        // The file is not in the copy; the phone may still have kept its preview.
        row.insert("mi".into(), json!(1));
        let preview = media::derive(media_item, archive, "");
        if let Ok(mut bar) = bar.lock() {
            bar.step(1);
        }
        return match preview {
            Ok(derived) => {
                fill(&mut row, media_item, derived);
                Prepared {
                    row: Some(Value::Object(row)),
                    failure: None,
                }
            }
            Err(error) => Prepared {
                row: Some(Value::Object(row)),
                failure: Some(format!("{id}: {}: {}", media_item.rel_path, error)),
            },
        };
    };

    let placed = match media::place(source, archive, true) {
        Ok(placed) => placed,
        Err(error) => {
            if let Ok(mut bar) = bar.lock() {
                bar.step(1);
            }
            return Prepared {
                row: Some(Value::Object(row)),
                failure: Some(format!("{id}: {}: {}", media_item.rel_path, error)),
            };
        }
    };
    row.insert("p".into(), json!(placed.rel_path));
    row.insert(
        "sz".into(),
        json!(media_item.bytes.unwrap_or_else(|| std::fs::metadata(source)
            .map(|meta| meta.len() as i64)
            .unwrap_or(0))),
    );
    let derived = media::derive(media_item, archive, &placed.sha256);
    if let Ok(mut bar) = bar.lock() {
        bar.step(1);
    }
    match derived {
        Ok(derived) => {
            fill(&mut row, media_item, derived);
            Prepared {
                row: Some(Value::Object(row)),
                failure: None,
            }
        }
        Err(error) => Prepared {
            row: Some(Value::Object(row)),
            failure: Some(format!("{id}: {}: {}", media_item.rel_path, error)),
        },
    }
}

/// Add whatever a derivative has to a media row.
fn fill(
    row: &mut Map<String, Value>,
    media_item: &crate::msgstore::Media,
    derived: media::Derived,
) {
    if let Some(width) = media_item.width.or(derived.width) {
        row.insert("w".into(), json!(width));
    }
    if let Some(height) = media_item.height.or(derived.height) {
        row.insert("h".into(), json!(height));
    }
    if let Some(duration) = media_item.duration_ms.or(derived.duration_ms) {
        row.insert("d".into(), json!(duration));
    }
    if let Some(thumb) = derived.thumb {
        row.insert("th".into(), json!(thumb));
    }
    if let Some(peaks) = derived.peaks {
        row.insert("pk".into(), json!(peaks));
    }
}

fn record(message: &Message, stamp: &str, media_row: Option<Value>) -> Value {
    let mut record = Map::new();
    record.insert("i".into(), json!(message.id));
    record.insert("t".into(), json!(message.ts));
    record.insert("s".into(), json!(stamp));
    record.insert("k".into(), json!(message.kind));
    if message.from_me {
        record.insert("f".into(), json!(1));
    }
    if let Some(sender) = &message.sender {
        record.insert("a".into(), json!(sender));
    }
    if !message.text.is_empty() {
        record.insert("x".into(), json!(message.text));
    }
    if let Some(quoted) = message.quoted_id {
        record.insert("q".into(), json!(quoted));
    }
    if message.edited {
        record.insert("e".into(), json!(1));
    }
    if message.revoked {
        record.insert("r".into(), json!(1));
    }
    if let Some(status) = message.status {
        if status != 0 {
            record.insert("st".into(), json!(status));
        }
    }
    if let Some(payload) = &message.payload {
        record.insert("pl".into(), payload.clone());
    }
    if !message.reactions.is_empty() {
        record.insert("rx".into(), json!(message.reactions));
    }
    if let Some(row) = media_row {
        record.insert("md".into(), row);
    }
    Value::Object(record)
}

/// A rendered stamp, or an empty string when the timestamp is unknown.
fn stamp(clock: &Clock, ts: i64) -> String {
    if ts > 0 {
        clock.local(ts)
    } else {
        String::new()
    }
}

fn archive_name(chat: &Chat, stat: &ChatStat, clock: &Clock) -> String {
    let stamp = if stat.last_ts > 0 {
        clock.local(stat.last_ts)[..10].to_string()
    } else {
        "0000-00-00".to_string()
    };
    format!("{stamp}-{}", slug(chat))
}

fn slug(chat: &Chat) -> String {
    let base: String = chat
        .name
        .to_lowercase()
        .replace('+', " ")
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let base = base
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base: String = base.chars().take(40).collect();
    // sha1, four hex digits: the folder name is what a person recognises on disk, and it is part of
    // the archive contract.
    let mut digest = sha1::Sha1::new();
    use sha1::Digest;
    digest.update(chat.jid.as_bytes());
    let hash = format!("{:x}", digest.finalize());
    format!(
        "{}-{}",
        if base.is_empty() {
            "chat".to_string()
        } else {
            base
        },
        &hash[..4]
    )
}

fn write_readme(archive: &Path, summary: &Summary, clock: &Clock, app_version: &str) -> Result<()> {
    let text = format!(
        "wexport archive — {}\n\nOpen index.html in any browser. No server is needed, nothing needs to be installed, and\nnothing is loaded from the network.\n\nBuilt ......... {} by wexport {}\nSource app .... WhatsApp {}\nTime zone ..... {} (timestamps are fixed strings with their UTC offset)\nMessages ...... {}\nMedia files ... {} ({} referenced but not present in the copied folder)\n\nThis folder is complete on its own: messages, data chunks, images, video and voice notes.\nKeep it as a folder; if you share it, share the whole folder (a zip of it works).\n",
        summary.name,
        jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%:z"),
        env!("CARGO_PKG_VERSION"),
        app_version,
        clock.name,
        summary.messages,
        summary.media,
        summary.missing
    );
    std::fs::write(archive.join("README.txt"), text)?;
    Ok(())
}

fn prune(archive: &Path, keep: &std::collections::HashSet<String>) -> Result<()> {
    for folder in ["media", "deriv"] {
        let root = archive.join(folder);
        prune_tree(archive, &root, keep);
        let _ = std::fs::remove_dir(&root);
    }
    Ok(())
}

/// Delete every file this build does not reference, then every folder that became empty.
fn prune_tree(archive: &Path, folder: &Path, keep: &std::collections::HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            prune_tree(archive, &path, keep);
            let _ = std::fs::remove_dir(&path);
        } else if let Ok(relative) = path.strip_prefix(archive) {
            if !keep.contains(relative.to_string_lossy().as_ref()) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn tree_bytes(root: &Path) -> u64 {
    let mut total = 0;
    let mut queue = vec![root.to_path_buf()];
    while let Some(folder) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                queue.push(path);
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

fn tzdata_version() -> String {
    read_version(Path::new("/usr/share/zoneinfo/tzdata.zi"))
}

/// First line of a tzdata release file ("tzdata2026a"); empty when the file is not there.
fn read_version(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.lines().next().map(|line| line.trim().to_string()))
        .unwrap_or_default()
}

pub fn write_index(out_root: &Path, summaries: &[Summary]) -> Result<PathBuf> {
    let items: String = summaries
        .iter()
        .filter(|summary| !summary.empty)
        .map(|summary| {
            let href = summary
                .archive
                .file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default();
            format!(
                "<li><a href=\"{}/index.html\">{}</a> <span>{} messages</span></li>",
                escape_html(&href),
                escape_html(&summary.name),
                summary.messages
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let page = format!(
        "<!doctype html>\n<html lang=\"en\"><meta charset=\"utf-8\"><title>wexport archives</title>\n<style>body{{font:16px/1.5 system-ui,sans-serif;max-width:44rem;margin:4rem auto;padding:0 1rem}}\nli{{margin:.4rem 0}}span{{color:#666;font-size:.9em}}</style>\n<h1>Archives</h1>\n<p>Each folder below is a complete archive: open its <code>index.html</code>. Nothing here needs a\nserver or wexport installed.</p>\n<ul>\n{items}\n</ul>\n<p>Built with wexport {}.</p>\n</html>\n",
        env!("CARGO_PKG_VERSION")
    );
    let target = out_root.join("index.html");
    std::fs::write(&target, page)?;
    Ok(target)
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msgstore::{Chat, Media};

    fn utc() -> Clock {
        Clock {
            tz: jiff::tz::TimeZone::UTC,
            name: "UTC".into(),
        }
    }

    fn stat(name: &str, last_ts: i64) -> ChatStat {
        ChatStat {
            chat: Chat {
                jid: format!("{name}@s.whatsapp.net"),
                name: name.into(),
                is_group: false,
            },
            messages: 1,
            first_ts: last_ts,
            last_ts,
            media_count: 0,
            media_bytes: 0,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("wexport-archive-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_named_zone_renders_its_own_offset() {
        let clock = Clock::named("Europe/Rome").unwrap();
        assert_eq!(clock.name, "Europe/Rome");
        // The fixture's first December message: 09:00Z is 10:00 in Rome in winter.
        assert_eq!(clock.local(1_796_115_600_000), "2026-12-01 10:00:00 +01:00");

        let error = Clock::named("Nowhere/Nothing")
            .err()
            .expect("an unknown zone is not a zone");
        assert!(
            error.message.contains("unknown time zone"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_unknown_time_renders_as_an_empty_stamp() {
        assert_eq!(stamp(&utc(), 0), "");
        assert_eq!(stamp(&utc(), -5), "");
        assert_eq!(stamp(&utc(), 1000), "1970-01-01 00:00:01 +00:00");
    }

    #[test]
    fn an_archive_without_a_timestamp_is_dated_zero() {
        let name = archive_name(&stat("Alice", 0).chat, &stat("Alice", 0), &utc());
        assert!(name.starts_with("0000-00-00-"));
    }

    #[test]
    fn the_size_of_a_tree_is_the_sum_of_its_files() {
        let root = scratch("bytes");
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("a"), b"123").unwrap();
        std::fs::write(root.join("data/b"), b"12345").unwrap();
        assert_eq!(tree_bytes(&root), 8);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_index_lists_the_archives_that_have_messages() {
        let root = scratch("index");
        let mut built = Summary {
            archive: root.join("2026-01-01-alice-0001"),
            name: "Alice".into(),
            messages: 3,
            media: 0,
            missing: 0,
            failures: Vec::new(),
            failure_count: 0,
            bytes: 0,
            first_ts: 0,
            last_ts: 0,
            people: 0,
            empty: false,
        };
        let mut empty = built.clone();
        empty.name = "Ghost".into();
        empty.archive = root.join("2026-01-01-ghost-0002");
        empty.messages = 0;
        empty.empty = true;

        let page = write_index(&root, &[built.clone(), empty]).unwrap();
        let html = std::fs::read_to_string(page).unwrap();
        assert!(html.contains("Alice"));
        assert!(!html.contains("Ghost"), "an empty chat is not in the index");

        built.name = "Bob & <Co>".into();
        let page = write_index(&root, &[built]).unwrap();
        let html = std::fs::read_to_string(page).unwrap();
        assert!(html.contains("Bob &amp; &lt;Co&gt;"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_tzdata_version_is_the_first_line_of_the_release_file() {
        let root = scratch("tz");
        let file = root.join("tzdata.zi");
        std::fs::write(&file, "tzdata2026a\n# rest\n").unwrap();
        assert_eq!(read_version(&file), "tzdata2026a");
        assert_eq!(read_version(&root.join("missing")), "");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A store that answers with one message and then fails, the way a corrupt database does.
    struct Failing {
        stat: ChatStat,
    }

    impl crate::source::Store for Failing {
        fn chat_stats(&self) -> Result<Vec<ChatStat>> {
            Ok(vec![self.stat.clone()])
        }

        fn each_message(
            &self,
            _chat: &Chat,
            sink: &mut dyn FnMut(Message) -> Result<()>,
        ) -> Result<()> {
            sink(Message {
                id: 1,
                ts: 1_000,
                from_me: false,
                kind: "text".into(),
                text: "half a chat".into(),
                sender: None,
                quoted_id: None,
                edited: false,
                revoked: false,
                status: None,
                payload: None,
                media: None,
                reactions: Vec::new(),
            })?;
            Err(Error::input("the database stopped answering"))
        }

        fn media_counts(&self) -> Result<(i64, i64)> {
            Ok((0, 0))
        }

        fn integrity_check(&self) -> Result<()> {
            Ok(())
        }

        fn diagnostics(&self) -> Vec<String> {
            Vec::new()
        }
    }

    #[test]
    fn a_build_that_fails_leaves_the_previous_archive_whole() {
        let root = scratch("staging");
        let stat = stat("Alice", 1_000);
        let archive = root.join(archive_name(&stat.chat, &stat, &utc()));
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join("README.txt"), b"the copy the user already had").unwrap();

        let clock = utc();
        let report = Report::new(false, false, false);
        let context = BuildContext {
            out_root: &root,
            clock: &clock,
            app_version: "2.26.34.7",
            jobs: 1,
            report: &report,
        };
        let store = Failing { stat: stat.clone() };
        let error = build_chat(&store, &stat, &context, "test").unwrap_err();
        assert!(
            error.message.contains("stopped answering"),
            "{}",
            error.message
        );

        assert_eq!(
            std::fs::read(archive.join("README.txt")).unwrap(),
            b"the copy the user already had",
            "a failed rebuild does not touch the archive that was there"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".building-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed build leaves no folder behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_build_reports_every_failure_but_keeps_twenty_samples() {
        let root = scratch("failures");
        // A file that is not an image where an image should be: deriving the thumbnail fails, which
        // is what a batch does with a media file the phone left half-copied.
        std::fs::create_dir_all(root.join("Media")).unwrap();
        std::fs::write(root.join("Media/broken.jpg"), b"not an image").unwrap();
        let archive = root.join("archive");
        let data = archive.join("data");
        let mut writer = chunks::Writer::new(&data, chunks::MAX_RECORDS).unwrap();
        let clock = utc();
        let report = Report::new(false, false, false);
        let context = BuildContext {
            out_root: &root,
            clock: &clock,
            app_version: "2.26.34.7",
            jobs: 1,
            report: &report,
        };
        let bar = Arc::new(Mutex::new(Bar::new("", 2, false)));

        // Twenty samples are the whole report, however many files fail.
        for already in [19, 20] {
            let mut summary = Summary {
                archive: archive.clone(),
                name: String::new(),
                messages: 0,
                media: 0,
                missing: 0,
                failures: vec!["sample".to_string(); already],
                failure_count: 0,
                bytes: 0,
                first_ts: 0,
                last_ts: 0,
                people: 0,
                empty: false,
            };
            let mut batch: Vec<Message> = (0..2)
                .map(|id| Message {
                    id,
                    ts: 1_000 + id,
                    from_me: false,
                    kind: "document".into(),
                    text: String::new(),
                    sender: None,
                    quoted_id: None,
                    edited: false,
                    revoked: false,
                    status: None,
                    payload: None,
                    media: Some(Media {
                        rel_path: "Media/broken.jpg".into(),
                        kind: "image".into(),
                        mime: None,
                        bytes: None,
                        width: None,
                        height: None,
                        duration_ms: None,
                        source: Some(root.join("Media/broken.jpg")),
                        thumbnail: None,
                    }),
                    reactions: Vec::new(),
                })
                .collect();

            flush(
                &mut batch,
                &mut writer,
                &mut summary,
                &mut std::collections::HashSet::new(),
                &mut std::collections::HashSet::new(),
                &context,
                &archive,
                &bar,
            )
            .unwrap();

            assert_eq!(summary.failure_count, 2);
            assert_eq!(summary.failures.len(), 20, "samples stop at twenty");
            assert_eq!(summary.messages, 2);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}

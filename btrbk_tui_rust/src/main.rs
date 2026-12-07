use chrono::{Local, NaiveDate, NaiveDateTime};
use ncurses::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::ffi::{CStr, OsStr};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// btrbk configuration, read to discover the backup target when the paths
/// come from the settings
const BTRBK_CONF: &str = "/etc/btrbk/btrbk.conf";
/// Programs run after the snapshots change (purge, btrbk run), in name order
/// like run-parts. Root-owned on purpose: the tool runs as root, and a hook
/// read from the user's configuration would let that user run anything as
/// root. btrbk-nas uses one to tell the NAS which snapshots this PC holds.
const POST_CHANGE_DIR: &str = "/etc/btrbk_tui/post-change.d";

const VERSION: &str = env!("CARGO_PKG_VERSION");

const KEY_ESC: i32 = 27;
const KEY_LF: i32 = 10;
const KEY_CR: i32 = 13;
const KEY_SPACE: i32 = 32;
const KEY_DEL: i32 = 127;
const KEY_BS: i32 = 8;

// How long status messages stay on screen
const STATUS_SHORT: Duration = Duration::from_secs(3);
const STATUS_MEDIUM: Duration = Duration::from_secs(5);
const STATUS_LONG: Duration = Duration::from_secs(10);
const STATUS_RESULT: Duration = Duration::from_secs(15);
const STATUS_CRITICAL: Duration = Duration::from_secs(60);

/// Lines of btrbk output kept in memory while creating snapshots.
const MAX_OUTPUT_LINES: usize = 1000;

/// Settings screen entries, in display order.
const SETTINGS: [&str; 6] = [
    "BTR Pool Directory",
    "Snapshots Directory",
    "Auto Cleanup .BROKEN",
    "Confirm Actions",
    "Show Timestamps",
    "Volumes From btrbk.conf",
];

/// Columns narrower than this cannot show a snapshot name: scroll instead.
const MIN_COLUMN_WIDTH: i32 = 22;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Config {
    btr_pool_dir: String,
    snapshots_dir: String,
    auto_cleanup: bool,
    confirm_actions: bool,
    show_timestamps: bool,
    theme: String,
    /// Take volumes, snapshot directories and targets from btrbk.conf instead
    /// of the two paths above. A configuration file written before this existed
    /// means "no" (the field's own default, not the struct's): whoever set the
    /// paths keeps them.
    #[serde(default)]
    use_btrbk_conf: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            btr_pool_dir: "/mnt/btr_pool".to_string(),
            snapshots_dir: "/mnt/btr_pool/btrbk_snapshots".to_string(),
            auto_cleanup: false,
            confirm_actions: true,
            show_timestamps: true,
            theme: "default".to_string(),
            use_btrbk_conf: true,
        }
    }
}

/// Snapshots grouped by subvolume ("@" first, then alphabetically); inside
/// each group the newest one comes first.
type SnapshotGroups = Vec<(String, Vec<String>)>;

/// A place btrbk sends backups to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BackupTarget {
    path: String,
    /// ssh command line up to the host; empty for a local target.
    rsh: Vec<String>,
    kind: String,
}

/// A subvolume btrbk takes snapshots of.
#[derive(Debug, PartialEq)]
struct Source {
    subvolume: PathBuf,
    snapshots_dir: PathBuf,
    /// What its snapshots are called: not always the name of the subvolume.
    name: String,
    targets: Vec<BackupTarget>,
}

/// The snapshots of one subvolume: a column of the main screen.
#[derive(Debug)]
struct SnapshotGroup {
    name: String,
    /// What a restore replaces.
    subvolume: PathBuf,
    snapshots_dir: PathBuf,
    /// Newest first.
    snapshots: Vec<String>,
    targets: Vec<BackupTarget>,
    /// The name, or the whole path when there are several pools.
    label: String,
}

impl SnapshotGroup {
    fn pool(&self) -> &Path {
        parent_dir(&self.subvolume)
    }
}

/// What a purge has to know about one subvolume.
struct PurgeCandidates {
    label: String,
    /// Oldest first, each with its UUID (None when it could not be read).
    snapshots: Vec<(PathBuf, Option<String>)>,
    /// UUIDs found on each of its backup targets.
    targets: Vec<HashSet<String>>,
}

/// How strictly a restore is verified.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SubvolumeKind {
    Root,
    Home,
    Other,
}

/// Outcome of a restore. The error variants carry the reason.
enum RestoreOutcome {
    /// Restore completed and verified.
    Success,
    /// Restore failed but rollback succeeded: the system is in its previous state.
    Failed(String),
    /// Restore failed AND rollback failed: inconsistent state, manual action needed.
    RollbackFailed(String),
}

/// What a purge would delete, computed before touching anything.
#[derive(Debug, Default, PartialEq)]
struct PurgePlan {
    /// Snapshots to delete, oldest first.
    delete: Vec<PathBuf>,
    /// Subvolumes left alone because they share no snapshot with a target.
    skipped: Vec<String>,
}

/// Where btrbk sends its backups, as far as ssh is concerned.
#[derive(Debug, PartialEq)]
struct SshTarget {
    host: String,
    port: Option<String>,
    path: String,
    user: Option<String>,
    identity: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Main,
    Settings,
}

struct App {
    config: Config,
    /// Where the configuration is saved.
    config_path: PathBuf,
    /// Where it was read from, when that is somewhere else (an old location).
    config_read_from: Option<PathBuf>,
    /// uid/gid to give a config written as root into the invoking user's home.
    config_owner: Option<(u32, u32)>,
    screen: Screen,
    selected_row: usize,
    selected_col: usize,
    status_message: String,
    status_until: Option<Instant>,
    reboot_needed: bool,
    // Snapshot cache: avoids rereading the filesystem on every frame.
    // None = cache invalidated (recomputed on the next access).
    snapshots_cache: Option<Rc<Vec<SnapshotGroup>>>,
    /// Why btrbk.conf is not being followed, when it should be.
    notice: Option<String>,
}

impl App {
    /// `config_file` is the --config option; without it the file is looked up
    /// with `config_candidates`.
    fn new(config_file: Option<PathBuf>) -> Self {
        let invoking = invoking_user();
        let (config_path, read_from) = match config_file {
            Some(path) => (path, None),
            None => {
                let candidates = config_candidates(
                    invoking.as_ref().map(|user| user.home.as_path()),
                    dirs::home_dir().as_deref(),
                );
                let found = candidates.iter().find(|path| path.is_file()).cloned();
                // An old location is read but never written: saving moves the
                // settings to the current name
                match found {
                    Some(path) if !is_legacy_config(&path) => (path, None),
                    other => (candidates[0].clone(), other),
                }
            }
        };
        let config_owner = invoking
            .filter(|user| config_path.starts_with(&user.home))
            .map(|user| (user.uid, user.gid));

        let mut app = App {
            config: Config::default(),
            config_read_from: read_from,
            config_owner,
            config_path,
            screen: Screen::Main,
            selected_row: 0,
            selected_col: 0,
            status_message: String::new(),
            status_until: None,
            reboot_needed: false,
            snapshots_cache: None,
            notice: None,
        };

        app.load_config();
        app
    }

    /// Returns the cached snapshots, recomputing them only if invalidated.
    fn snapshots_cached(&mut self) -> Rc<Vec<SnapshotGroup>> {
        if let Some(cached) = &self.snapshots_cache {
            return Rc::clone(cached);
        }
        let fresh = Rc::new(self.get_snapshots());
        self.snapshots_cache = Some(Rc::clone(&fresh));
        fresh
    }

    /// Invalidates the cache: the next access rereads the filesystem.
    fn invalidate_snapshots(&mut self) {
        self.snapshots_cache = None;
    }

    fn load_config(&mut self) {
        let source = self.config_read_from.as_ref().unwrap_or(&self.config_path);
        if let Ok(content) = fs::read_to_string(source)
            && let Ok(saved_config) = serde_json::from_str::<Config>(&content)
        {
            self.config = saved_config;
        }
    }

    fn save_config(&mut self) -> bool {
        let Ok(json) = serde_json::to_string_pretty(&self.config) else {
            return false;
        };

        // Directories about to be created, so that they can be handed over too
        let mut created = Vec::new();
        let mut dir = self.config_path.parent();
        while let Some(path) = dir.filter(|path| !path.exists()) {
            created.push(path.to_path_buf());
            dir = path.parent();
        }
        if let Some(parent) = self.config_path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return false;
        }
        if fs::write(&self.config_path, json).is_err() {
            return false;
        }

        // Written as root into the invoking user's home: give it back to them,
        // or their next edit of their own file would need root
        if let Some((uid, gid)) = self.config_owner {
            for path in created.iter().chain(std::iter::once(&self.config_path)) {
                let _ = std::os::unix::fs::chown(path, Some(uid), Some(gid));
            }
        }
        self.config_read_from = None;
        true
    }

    /// Snapshots grouped by subvolume. When btrbk cannot tell its
    /// configuration (a rescue system without it, for instance) the paths in
    /// the settings are used, and `notice` says why.
    fn get_snapshots(&mut self) -> Vec<SnapshotGroup> {
        self.notice = None;
        if self.config.use_btrbk_conf {
            match groups_from_btrbk() {
                Ok(groups) => return groups,
                Err(reason) => {
                    self.notice =
                        Some(format!("btrbk.conf not usable ({}), using the paths in Settings", reason));
                }
            }
        }
        self.groups_from_settings().unwrap_or_default()
    }

    fn groups_from_settings(&self) -> std::io::Result<Vec<SnapshotGroup>> {
        let pool = Path::new(&self.config.btr_pool_dir);
        let snapshots_dir = Path::new(&self.config.snapshots_dir);
        // The subvolume to replace is the snapshot prefix, untouched:
        // "@" -> @, "@home" -> @home, "@root" -> @root (never mistaken for "@")
        Ok(group_snapshots(list_directories(snapshots_dir)?.into_iter())
            .into_iter()
            .map(|(name, snapshots)| SnapshotGroup {
                subvolume: pool.join(&name),
                snapshots_dir: snapshots_dir.to_path_buf(),
                snapshots,
                targets: Vec::new(),
                label: name.clone(),
                name,
            })
            .collect())
    }

    fn format_snapshot_name(&self, snapshot: &str) -> String {
        if self.config.show_timestamps
            && let Some((_, timestamp)) = split_snapshot_name(snapshot)
            && let Some(dt) = parse_btrbk_timestamp(timestamp)
        {
            return format!("{} ({})", snapshot, dt.format("%Y-%m-%d %H:%M:%S"));
        }
        snapshot.to_string()
    }

    fn init_colors(&self) {
        start_color();
        use_default_colors();

        init_pair(1, COLOR_BLACK, COLOR_CYAN); // Selected item
        init_pair(2, COLOR_RED, -1); // Headers
        init_pair(3, COLOR_GREEN, -1); // Success
        init_pair(4, COLOR_YELLOW, -1); // Warning
        init_pair(5, COLOR_WHITE, COLOR_BLACK); // Status bar
        init_pair(6, COLOR_CYAN, -1); // Info
    }

    fn set_status(&mut self, message: &str, duration: Duration) {
        self.status_message = message.to_string();
        self.status_until = Some(Instant::now() + duration);
    }

    /// Shows a message right away, before an operation that blocks the interface.
    /// `set_status` alone is not enough: the message would only be drawn on the
    /// next frame, that is once the operation is over.
    fn show_busy(&mut self, message: &str) {
        self.set_status(message, STATUS_SHORT);
        self.draw_screen();
        refresh();
    }

    /// Runs `btrbk run --progress`, streaming its output to the screen.
    fn create_snapshot(&self) -> Result<(), String> {
        let (height, _) = get_max_yx();

        erase();
        self.draw_header();

        let title = "Creating Snapshots with btrbk...";
        attron(COLOR_PAIR(2) | A_BOLD());
        put_centered(4, title);
        attroff(COLOR_PAIR(2) | A_BOLD());

        attron(A_DIM());
        put_centered(6, "Press ESC to cancel or wait for completion");
        attroff(A_DIM());

        // Simple output area - only horizontal borders
        let output_start_y = 8;
        let output_height = (height - 12).max(1);
        put_separator(output_start_y - 1);
        put_separator(output_start_y + output_height);
        refresh();

        let mut command = Command::new("btrbk");
        command
            .args(["run", "--progress"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own session: no controlling terminal, so a stray ssh password prompt
        // fails instead of scribbling over the curses screen, and the whole
        // process tree (btrfs send, ssh, pv) can be signalled at once on cancel.
        // SAFETY: setsid() is async-signal-safe and touches no shared state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut process = command
            .spawn()
            .map_err(|err| format!("cannot run btrbk: {}", err))?;

        let (Some(stdout), Some(stderr)) = (process.stdout.take(), process.stderr.take()) else {
            let _ = process.kill();
            let _ = process.wait();
            return Err("failed to capture btrbk output".to_string());
        };

        // The threads end on their own when the pipes close
        let (tx, rx) = mpsc::channel();
        let tx_stderr = tx.clone();
        thread::spawn(move || forward_stream(stdout, &tx));
        thread::spawn(move || forward_stream(stderr, &tx_stderr));

        let group = -(process.id() as libc::pid_t);
        let mut log = OutputLog::default();
        let mut cancelled_at: Option<Instant> = None;
        let mut exited_at: Option<Instant> = None;
        let mut killed = false;

        timeout(50);
        loop {
            if getch() == KEY_ESC && cancelled_at.is_none() {
                // SIGINT to the whole group is what Ctrl-C does in a shell, the
                // case btrbk is written for: it aborts and logs the transaction.
                unsafe { libc::kill(group, libc::SIGINT) };
                cancelled_at = Some(Instant::now());
                attron(COLOR_PAIR(4) | A_BOLD());
                put_centered(height - 2, "Cancelling, waiting for btrbk to stop...");
                attroff(COLOR_PAIR(4) | A_BOLD());
                refresh();
            }

            if let Some(since) = cancelled_at
                && !killed
                && since.elapsed() > Duration::from_secs(5)
            {
                unsafe { libc::kill(group, libc::SIGKILL) };
                killed = true;
            }

            let mut dirty = false;
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok((text, transient)) => {
                        dirty |= log.push(&text, transient);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if dirty {
                render_output_area(&log.lines, output_start_y, output_height);
                refresh();
            }
            // Leave only once btrbk is gone, so the SIGKILL escalation above
            // stays armed. If something still holds the pipes open after it
            // exited, do not wait for it forever.
            if exited_at.is_none() && matches!(process.try_wait(), Ok(Some(_))) {
                exited_at = Some(Instant::now());
            }
            if let Some(since) = exited_at
                && (disconnected || (!dirty && since.elapsed() > Duration::from_millis(500)))
            {
                break;
            }
        }

        let succeeded = process.wait().map(|status| status.success()).unwrap_or(false);
        timeout(100);

        if cancelled_at.is_some() {
            // btrbk has cleaned up and gone: whatever ignored SIGINT must not
            // outlive the cancel as an orphan running as root
            unsafe { libc::kill(group, libc::SIGKILL) };
            return Err("cancelled by user".to_string());
        }

        // ASCII only: under pkexec the locale is C and glyphs would be garbled
        let (pair, message) = if succeeded {
            (3, "[OK] Snapshots created successfully! Press any key to continue...")
        } else {
            (4, "[FAILED] Error creating snapshots! Press any key to continue...")
        };
        attron(COLOR_PAIR(pair) | A_BOLD());
        put_centered(height - 2, message);
        attroff(COLOR_PAIR(pair) | A_BOLD());
        refresh();

        timeout(-1);
        getch();
        timeout(100);

        if succeeded {
            Ok(())
        } else {
            Err(log
                .lines
                .last()
                .cloned()
                .unwrap_or_else(|| "btrbk exited with an error".to_string()))
        }
    }

    /// Works out which old snapshots can go, keeping the ones the backup
    /// target still needs.
    ///
    /// btrbk does not protect snapshots that serve as parent for incremental
    /// backups (see btrbk.conf(5)), so deleting the newest snapshot the target
    /// also holds forces the next run into a full send — for a large subvolume
    /// that means hours of transfer. We therefore keep the newest snapshot
    /// present on the target *and* everything after it.
    ///
    /// Fails when a target cannot be queried: the caller must then refuse to
    /// purge, since it cannot tell which snapshot is still needed.
    fn plan_purge(&self) -> Result<PurgePlan, String> {
        let groups = if self.config.use_btrbk_conf {
            groups_from_btrbk().map_err(|reason| format!("btrbk.conf not usable: {}", reason))?
        } else {
            let target = target_from_conf()?;
            let mut groups = self
                .groups_from_settings()
                .map_err(|err| format!("cannot read snapshots directory: {}", err))?;
            for group in &mut groups {
                group.targets = vec![target.clone()];
            }
            groups
        };

        let mut received: HashMap<BackupTarget, HashSet<String>> = HashMap::new();
        let mut candidates = Vec::new();
        for group in groups.iter().filter(|group| group.snapshots.len() > 1) {
            let mut targets = Vec::new();
            for target in &group.targets {
                if !received.contains_key(target) {
                    received.insert(target.clone(), received_uuids(target)?);
                }
                targets.push(received[target].clone());
            }
            let snapshots = group
                .snapshots
                .iter()
                .rev() // oldest first
                .map(|name| {
                    let path = group.snapshots_dir.join(name);
                    let uuid = local_subvolume_uuid(&path);
                    (path, uuid)
                })
                .collect();
            candidates.push(PurgeCandidates { label: group.label.clone(), snapshots, targets });
        }
        Ok(compute_purge_plan(&candidates))
    }

    /// Where restores leave their .BROKEN subvolumes: next to what they replace.
    fn pool_dirs(&self) -> Vec<PathBuf> {
        if self.config.use_btrbk_conf
            && let Ok(sources) = btrbk_sources()
        {
            let mut pools: Vec<PathBuf> = Vec::new();
            for source in &sources {
                let pool = parent_dir(&source.subvolume);
                // volumes not mounted right now are left out
                if pool.is_dir() && !pools.iter().any(|known| known == pool) {
                    pools.push(pool.to_path_buf());
                }
            }
            return pools;
        }
        vec![PathBuf::from(&self.config.btr_pool_dir)]
    }

    fn draw_header(&self) {
        let (_, width) = get_max_yx();

        let title = format!("BTRBK TUI v{}", VERSION);
        attron(COLOR_PAIR(5) | A_BOLD());
        put(0, 0, &format!("{:^width$}", title, width = width.max(0) as usize));
        attroff(COLOR_PAIR(5) | A_BOLD());

        put_separator(1);
    }

    fn draw_footer(&self) {
        let (height, _) = get_max_yx();

        let footer_text = match self.screen {
            Screen::Main => {
                let mut keys = vec![
                    "Up/Down: Navigate",
                    "Left/Right: Switch",
                    "ENTER: Restore",
                    "S: Settings",
                    "R: Refresh",
                    "I: Snapshot",
                    "P: Purge OLD",
                    "B: Clean BROKEN",
                ];
                if self.reboot_needed {
                    keys.push("H: REBOOT");
                }
                keys.push("Q: Quit");
                keys.join(" | ")
            }
            Screen::Settings => {
                "Up/Down: Navigate | ENTER: Edit | SPACE: Toggle | S: Save | ESC: Back | Q: Quit"
                    .to_string()
            }
        };

        put_separator(height - 2);
        attron(COLOR_PAIR(5));
        put(height - 1, 0, &footer_text);
        attroff(COLOR_PAIR(5));
    }

    fn draw_status(&mut self) {
        let (height, _) = get_max_yx();

        if self.status_until.is_some_and(|until| Instant::now() < until) {
            attron(COLOR_PAIR(6));
            put(height - 3, 0, &self.status_message);
            attroff(COLOR_PAIR(6));
            return;
        }

        self.status_message.clear();
        self.status_until = None;

        // Show reboot warning only when no temporary messages are active
        if self.reboot_needed {
            attron(COLOR_PAIR(4) | A_BOLD());
            put(height - 3, 0, "WARNING: REBOOT REQUIRED - Press H to reboot system");
            attroff(COLOR_PAIR(4) | A_BOLD());
        }
    }

    /// Brings the selection back within bounds: lists change after refresh,
    /// purge and restore, and a selection past the end would be invisible.
    fn clamp_selection(&mut self, groups: &[SnapshotGroup]) {
        self.selected_col = self.selected_col.min(groups.len().saturating_sub(1));
        let rows = groups.get(self.selected_col).map_or(0, |group| group.snapshots.len());
        self.selected_row = self.selected_row.min(rows.saturating_sub(1));
    }

    fn draw_main_screen(&mut self) {
        let (height, width) = get_max_yx();
        let groups = self.snapshots_cached();

        self.clamp_selection(&groups);
        let (first_col, columns) = visible_columns(self.selected_col, groups.len(), width);

        // Where the selected column lives: each volume has its own paths
        let mut info = if let Some(group) = groups.get(self.selected_col) {
            format!("Pool: {} | Snapshots: {}", group.pool().display(), group.snapshots_dir.display())
        } else if self.config.use_btrbk_conf && self.notice.is_none() {
            "Volumes from btrbk.conf".to_string()
        } else {
            format!("Pool: {} | Snapshots: {}", self.config.btr_pool_dir, self.config.snapshots_dir)
        };
        if columns < groups.len() {
            info = format!("[columns {}-{} of {}] {}", first_col + 1, first_col + columns, groups.len(), info);
        }
        attron(A_DIM());
        put(2, 2, &info);
        attroff(A_DIM());
        if let Some(notice) = &self.notice {
            attron(COLOR_PAIR(4));
            put(1, 2, &format!(" {} ", notice));
            attroff(COLOR_PAIR(4));
        }

        if groups.is_empty() {
            attron(COLOR_PAIR(4) | A_BOLD());
            put_centered(height / 2, "No snapshots found!");
            attroff(COLOR_PAIR(4) | A_BOLD());
            attron(A_DIM());
            put_centered(height / 2 + 1, "S: check the paths | I: create snapshots");
            attroff(A_DIM());
            return;
        }

        // Calculate column positions dynamically
        let col_width = ((width - 4) / columns as i32).max(1);
        let text_width = (col_width - 2).max(1) as usize;
        let start_y = 4;
        // Rows from start_y down to the line above the status bar; the row in
        // between is kept for the "more below" indicator
        let visible = (height - 4 - start_y - 1).max(1) as usize;

        for (col_idx, group) in groups.iter().enumerate().skip(first_col).take(columns) {
            let snapshots = &group.snapshots;
            let col_x = 2 + ((col_idx - first_col) as i32) * col_width;

            let mut header = format!("{} ({})", group.name.to_uppercase(), snapshots.len());
            if group.label != group.name {
                // several pools: say which one
                header += &format!(" {}", group.pool().display());
            }
            attron(COLOR_PAIR(2) | A_BOLD());
            put(start_y - 1, col_x, &truncate_str(&header, text_width));
            attroff(COLOR_PAIR(2) | A_BOLD());

            // Only the selected column scrolls, just enough to keep the cursor visible
            let first = if col_idx == self.selected_col {
                (self.selected_row + 1).saturating_sub(visible)
            } else {
                0
            };

            for (row, snapshot) in snapshots.iter().enumerate().skip(first).take(visible) {
                let y = start_y + (row - first) as i32;
                let shown = truncate_str(&self.format_snapshot_name(snapshot), text_width);
                let selected = col_idx == self.selected_col && row == self.selected_row;
                if selected {
                    attron(COLOR_PAIR(1));
                }
                put(y, col_x, &shown);
                if selected {
                    attroff(COLOR_PAIR(1));
                }
            }

            if snapshots.len() > visible {
                let last = (first + visible).min(snapshots.len());
                let range = format!("[{}-{} of {}]", first + 1, last, snapshots.len());
                attron(A_DIM());
                put(start_y + visible as i32, col_x, &truncate_str(&range, text_width));
                attroff(A_DIM());
            }
        }
    }

    fn draw_settings_screen(&self) {
        let (height, _) = get_max_yx();
        let yes_no = |flag: bool| if flag { "Yes" } else { "No" };
        let unused = if self.config.use_btrbk_conf { "  (only if btrbk.conf is not usable)" } else { "" };
        let values = [
            &format!("{}{}", self.config.btr_pool_dir, unused),
            &format!("{}{}", self.config.snapshots_dir, unused),
            yes_no(self.config.auto_cleanup),
            yes_no(self.config.confirm_actions),
            yes_no(self.config.show_timestamps),
            yes_no(self.config.use_btrbk_conf),
        ];

        let start_y = 4;

        attron(COLOR_PAIR(2) | A_BOLD());
        put(start_y - 1, 4, "SETTINGS");
        attroff(COLOR_PAIR(2) | A_BOLD());

        for (i, (label, value)) in SETTINGS.iter().zip(values).enumerate() {
            let y = start_y + (i * 2) as i32;
            if y >= height - 6 {
                break;
            }

            if i == self.selected_row {
                attron(COLOR_PAIR(1));
            }
            put(y, 4, &format!("{}:", label));
            put(y + 1, 6, value);
            if i == self.selected_row {
                attroff(COLOR_PAIR(1));
            }
        }

        // Config file info
        let config_exists = if self.config_path.exists() { "EXISTS" } else { "NOT FOUND" };
        attron(A_DIM());
        put(
            height - 5,
            4,
            &format!("Config: {} ({})", self.config_path.display(), config_exists),
        );
        if let Some(old) = &self.config_read_from {
            put(
                height - 4,
                4,
                &format!("Read from the old location {}: saving moves it", old.display()),
            );
        }
        attroff(A_DIM());
    }

    fn draw_screen(&mut self) {
        // erase() and not clear(): clear() forces a full terminal repaint on
        // every refresh, which means flicker on every frame
        erase();
        self.draw_header();
        match self.screen {
            Screen::Main => self.draw_main_screen(),
            Screen::Settings => self.draw_settings_screen(),
        }
        self.draw_status();
        self.draw_footer();
    }

    fn confirm_dialog(&self, message: &str) -> bool {
        if !self.config.confirm_actions {
            return true;
        }

        let (height, width) = get_max_yx();
        let width = width.max(0) as usize;
        let hint = "Y: Yes | N: No";
        let lines: Vec<&str> = message.lines().collect();
        let longest = lines.iter().map(|line| line.chars().count()).max().unwrap_or(0);
        let wanted = longest.max(hint.len()) + 6;
        let dialog_width = wanted.min(width.saturating_sub(4)).max(8);
        // border, message, blank, hint, border
        let dialog_height = lines.len() as i32 + 4;
        let dialog_y = height / 2 - dialog_height / 2;
        let dialog_x = (width.saturating_sub(dialog_width) / 2) as i32;
        let inner = dialog_width - 2;

        let border = format!("+{}+", "-".repeat(inner));
        let blank = format!("|{}|", " ".repeat(inner));
        attron(A_BOLD());
        put(dialog_y, dialog_x, &border);
        for i in 1..dialog_height - 1 {
            put(dialog_y + i, dialog_x, &blank);
        }
        put(dialog_y + dialog_height - 1, dialog_x, &border);
        attroff(A_BOLD());

        for (i, line) in lines.iter().enumerate() {
            put(dialog_y + 1 + i as i32, dialog_x + 3, &truncate_str(line, inner.saturating_sub(4)));
        }
        put(dialog_y + dialog_height - 2, dialog_x + 3, &truncate_str(hint, inner.saturating_sub(4)));
        refresh();

        timeout(-1);
        let answer = loop {
            match getch() {
                KEY_ESC => break false,
                key => match key_char(key) {
                    Some('y') => break true,
                    Some('n') => break false,
                    _ => {}
                },
            }
        };
        timeout(100);
        answer
    }

    /// Replaces the subvolume `current_subvol` with a writable snapshot of
    /// `source_path`, keeping the previous one as .BROKEN.
    fn restore_snapshot(&self, source_path: &Path, current_subvol: &Path) -> RestoreOutcome {
        // Pre-check: the source snapshot must exist before touching the current subvolume
        if !source_path.exists() {
            return RestoreOutcome::Failed(format!("{} no longer exists", source_path.display()));
        }

        // Generate unique .BROKEN name with timestamp
        let timestamp = Local::now().format("%Y%m%d_%H%M%S");
        let mut broken_subvol = current_subvol.as_os_str().to_owned();
        broken_subvol.push(format!(".BROKEN.{}", timestamp));
        let broken_subvol = PathBuf::from(broken_subvol);
        // Before the move: afterwards / and /home are mounted from the .BROKEN one
        let kind = subvolume_kind(&read_mountinfo(), &real_path(current_subvol));

        let current_existed = current_subvol.exists();

        if current_existed {
            // Guard: it must be a real btrfs subvolume before moving it
            // (avoids moving/destroying a plain directory by mistake)
            if let Err(reason) =
                run_command(&["btrfs", "subvolume", "show", &current_subvol.to_string_lossy()])
            {
                return RestoreOutcome::Failed(format!(
                    "{} is not a btrfs subvolume: {}",
                    current_subvol.display(),
                    reason
                ));
            }

            // rename(2) would silently replace an empty directory
            if broken_subvol.exists() {
                return RestoreOutcome::Failed(format!("{} already exists", broken_subvol.display()));
            }

            // Move current to .BROKEN. rename(2) rather than mv: across
            // filesystems it fails instead of starting to copy a subvolume
            if let Err(err) = fs::rename(current_subvol, &broken_subvol) {
                return RestoreOutcome::Failed(format!("cannot move {}: {}", current_subvol.display(), err));
            }
        }

        // Rollback: puts the original subvolume back in place
        let roll_back = |reason: String| -> RestoreOutcome {
            if current_existed && let Err(err) = fs::rename(&broken_subvol, current_subvol) {
                return RestoreOutcome::RollbackFailed(format!(
                    "{}; original kept as {} ({})",
                    reason,
                    broken_subvol.display(),
                    err
                ));
            }
            RestoreOutcome::Failed(reason)
        };

        // Create new snapshot
        if let Err(reason) = run_command(&[
            "btrfs",
            "subvolume",
            "snapshot",
            &source_path.to_string_lossy(),
            &current_subvol.to_string_lossy(),
        ]) {
            return roll_back(format!("snapshot failed: {}", reason));
        }

        // Check that the restore worked
        if let Err(reason) = verify_restore_success(current_subvol, kind) {
            // Full rollback: remove the failed subvolume and restore the original
            if let Err(err) =
                run_command(&["btrfs", "subvolume", "delete", &current_subvol.to_string_lossy()])
            {
                // The failed subvolume still holds the path: the original cannot go back
                return RestoreOutcome::RollbackFailed(format!(
                    "{}; cannot remove the failed restore ({}), original kept as {}",
                    reason,
                    err,
                    broken_subvol.display()
                ));
            }
            return roll_back(reason);
        }

        // Auto cleanup if enabled - remove .BROKEN only after a successful restore
        if self.config.auto_cleanup && current_existed {
            let _ = run_command(&["btrfs", "subvolume", "delete", &broken_subvol.to_string_lossy()]);
        }

        RestoreOutcome::Success
    }

    fn handle_main_input(&mut self, key: i32) {
        let groups = self.snapshots_cached();
        self.clamp_selection(&groups);

        match key {
            KEY_UP => self.selected_row = self.selected_row.saturating_sub(1),
            KEY_DOWN => {
                self.selected_row += 1;
                self.clamp_selection(&groups);
            }
            KEY_LEFT => {
                self.selected_col = self.selected_col.saturating_sub(1);
                self.clamp_selection(&groups);
            }
            KEY_RIGHT => {
                self.selected_col += 1;
                self.clamp_selection(&groups);
            }
            KEY_HOME => self.selected_row = 0,
            KEY_END => {
                self.selected_row = usize::MAX;
                self.clamp_selection(&groups);
            }
            KEY_LF | KEY_CR | KEY_ENTER => self.handle_snapshot_selection(&groups),
            _ => match key_char(key) {
                Some('s') => {
                    self.screen = Screen::Settings;
                    self.selected_row = 0;
                }
                Some('r') => {
                    self.invalidate_snapshots();
                    self.set_status("Snapshots refreshed", STATUS_SHORT);
                }
                Some('h') => self.handle_reboot(),
                Some('p') => self.handle_purge(),
                Some('b') => self.handle_clean_broken(),
                Some('i') => self.handle_create_snapshot(),
                _ => {}
            },
        }
    }

    fn handle_reboot(&mut self) {
        if !self.reboot_needed {
            self.set_status("No reboot needed", STATUS_SHORT);
        } else if self.confirm_dialog("Reboot system now?") {
            let _ = run_command(&["sync"]);
            if let Err(reason) = run_command(&["reboot"]) {
                self.set_status(&format!("Error: reboot failed: {}", reason), STATUS_LONG);
            }
        } else {
            self.set_status("Reboot cancelled", STATUS_SHORT);
        }
    }

    fn handle_purge(&mut self) {
        // querying the target over ssh takes a moment: say so before blocking
        self.show_busy("Checking backup target...");

        let plan = match self.plan_purge() {
            Ok(plan) => plan,
            Err(reason) => {
                self.set_status(
                    &format!("Nothing purged (chain left intact): {}", reason),
                    STATUS_RESULT,
                );
                return;
            }
        };

        let skipped = if plan.skipped.is_empty() {
            String::new()
        } else {
            format!(" ({} skipped: nothing in common with the backup target)", plan.skipped.join(", "))
        };

        if plan.delete.is_empty() {
            self.set_status(&format!("No old snapshots to purge{}", skipped), STATUS_LONG);
            return;
        }

        self.draw_screen();
        let question = format!(
            "Delete {} old snapshots? The backup chain is kept.",
            plan.delete.len()
        );
        if !self.confirm_dialog(&question) {
            self.set_status("Purge cancelled", STATUS_SHORT);
            return;
        }

        self.show_busy("Purging old snapshots...");
        let (deleted, failed) = delete_subvolumes(&plan.delete);
        self.invalidate_snapshots();
        let hooks = if deleted > 0 { self.run_post_change_hooks() } else { String::new() };

        if failed == 0 {
            self.set_status(&format!("Purged {} old snapshots{}{}", deleted, skipped, hooks), STATUS_RESULT);
        } else {
            self.set_status(
                &format!("Purged {} old snapshots, {} could NOT be deleted{}{}", deleted, failed, skipped, hooks),
                STATUS_RESULT,
            );
        }
    }

    fn handle_clean_broken(&mut self) {
        let pools = self.pool_dirs();
        let places: Vec<String> = pools.iter().map(|pool| pool.display().to_string()).collect();
        if !self.confirm_dialog(&format!("Delete all .BROKEN subvolumes in these places?\n{}", places.join("\n"))) {
            self.set_status("Clean cancelled", STATUS_SHORT);
            return;
        }

        self.show_busy("Cleaning .BROKEN subvolumes...");
        match clean_broken_subvolumes(&pools) {
            Err(reason) => self.set_status(&format!("Error: {}", reason), STATUS_LONG),
            Ok((0, 0)) => self.set_status("No .BROKEN subvolumes found", STATUS_MEDIUM),
            Ok((deleted, 0)) => {
                self.set_status(&format!("Cleaned {} .BROKEN subvolumes", deleted), STATUS_RESULT);
            }
            Ok((deleted, failed)) => self.set_status(
                &format!(
                    "Cleaned {} .BROKEN subvolumes, {} could NOT be deleted (still mounted?)",
                    deleted, failed
                ),
                STATUS_RESULT,
            ),
        }
    }

    fn handle_create_snapshot(&mut self) {
        if !self.confirm_dialog("Create new snapshots with btrbk?") {
            self.set_status("Snapshot creation cancelled", STATUS_SHORT);
            return;
        }

        let result = self.create_snapshot();
        // even an interrupted run may have created snapshots already
        self.invalidate_snapshots();
        let hooks = self.run_post_change_hooks();
        match result {
            Ok(()) => self.set_status(&format!("Snapshots created successfully{}", hooks), STATUS_LONG),
            Err(reason) => {
                self.set_status(&format!("Snapshot creation failed: {}{}", reason, hooks), STATUS_RESULT);
            }
        }
    }

    /// Runs the post-change hooks. Returns what to add to the status line:
    /// nothing when they all succeed (or there are none).
    fn run_post_change_hooks(&mut self) -> String {
        let hooks = post_change_hooks(Path::new(POST_CHANGE_DIR));
        if hooks.is_empty() {
            return String::new();
        }
        self.show_busy("Running post-change hooks...");
        let failures: Vec<String> = hooks
            .iter()
            .filter_map(|hook| {
                let name = hook.file_name()?.to_string_lossy().into_owned();
                run_command(&[hook.to_str()?]).err().map(|reason| format!("{}: {}", name, reason))
            })
            .collect();
        if failures.is_empty() {
            String::new()
        } else {
            format!(" (hook failed: {})", failures.join("; "))
        }
    }

    fn handle_snapshot_selection(&mut self, groups: &[SnapshotGroup]) {
        let Some(group) = groups.get(self.selected_col) else {
            return;
        };
        let Some(snapshot) = group.snapshots.get(self.selected_row) else {
            return;
        };
        let (subvol_name, target) = (&group.name, &group.subvolume);

        if let Some(blocker) =
            restore_blocker(&read_mountinfo(), &real_path(target), &real_path(&group.snapshots_dir))
        {
            self.set_status(&format!("Cannot restore {}: {}", subvol_name, blocker), STATUS_RESULT);
            return;
        }

        // The dialog names the path that will be touched: with a wrong pool in
        // the settings a new subvolume would be created instead of replaced
        let effect = if target.exists() {
            format!("Replaces {} (the old one is kept as .BROKEN)", target.display())
        } else {
            format!("WARNING: {} does not exist, it will be CREATED", target.display())
        };
        if !self.confirm_dialog(&format!("Restore {} from {}?\n{}", subvol_name, snapshot, effect)) {
            self.set_status("Restore cancelled", STATUS_SHORT);
            return;
        }

        self.show_busy(&format!("Restoring {}...", subvol_name));

        match self.restore_snapshot(&group.snapshots_dir.join(snapshot), target) {
            RestoreOutcome::Success => {
                self.reboot_needed = true;
                self.set_status(
                    &format!("{} restored! Press H to reboot when ready", subvol_name),
                    STATUS_RESULT,
                );
            }
            RestoreOutcome::Failed(reason) => {
                self.set_status(
                    &format!("Error: {} restore failed, rolled back: {}", subvol_name, reason),
                    STATUS_RESULT,
                );
            }
            RestoreOutcome::RollbackFailed(reason) => {
                self.set_status(
                    &format!(
                        "CRITICAL: {} restore AND rollback failed, manual recovery needed: {}",
                        subvol_name, reason
                    ),
                    STATUS_CRITICAL,
                );
            }
        }
        self.invalidate_snapshots();
    }

    fn handle_settings_input(&mut self, key: i32) {
        match key {
            KEY_UP => self.selected_row = self.selected_row.saturating_sub(1),
            KEY_DOWN => self.selected_row = (self.selected_row + 1).min(SETTINGS.len() - 1),
            KEY_LF | KEY_CR | KEY_ENTER => self.edit_setting(),
            KEY_SPACE => self.toggle_setting(),
            KEY_ESC => {
                self.screen = Screen::Main;
                self.selected_row = 0;
            }
            _ => {
                if key_char(key) == Some('s') {
                    if self.save_config() {
                        self.set_status("Configuration saved", STATUS_MEDIUM);
                    } else {
                        self.set_status("Error: failed to save configuration", STATUS_LONG);
                    }
                }
            }
        }
    }

    fn edit_setting(&mut self) {
        if self.selected_row > 1 {
            // everything after the two paths is a switch
            self.toggle_setting();
            return;
        }

        let (height, width) = get_max_yx();
        let field_name = if self.selected_row == 0 { "btr_pool_dir" } else { "snapshots_dir" };
        let current_value = if self.selected_row == 0 {
            self.config.btr_pool_dir.clone()
        } else {
            self.config.snapshots_dir.clone()
        };

        // Clear area for input
        let blank = " ".repeat((width - 8).max(0) as usize);
        for i in 0..5 {
            put(height / 2 - 2 + i, 4, &blank);
        }

        let input_y = height / 2 + 1;
        let input_x = 9;
        let input_width = (width - input_x - 4).max(1) as usize;
        put(height / 2 - 1, 4, &format!("Edit {}: ", field_name));
        put(height / 2, 4, &format!("Current: {}", current_value));
        put(input_y, 4, "New: ");
        put(height / 2 + 3, 4, "Press ENTER to confirm, ESC to cancel");

        curs_set(CURSOR_VISIBILITY::CURSOR_VISIBLE);
        timeout(-1);

        let mut input = String::new();
        let confirmed = loop {
            // When the text does not fit, show its tail: where the typing happens
            let tail: String = {
                let count = input.chars().count();
                input.chars().skip(count.saturating_sub(input_width)).collect()
            };
            put(input_y, input_x, &" ".repeat(input_width));
            put(input_y, input_x, &tail);
            mv(input_y, input_x + tail.chars().count() as i32);
            refresh();

            match getch() {
                KEY_LF | KEY_CR | KEY_ENTER => break true,
                KEY_ESC => break false,
                KEY_BACKSPACE | KEY_DEL | KEY_BS => {
                    input.pop();
                }
                ch if (32..127).contains(&ch) => input.push(ch as u8 as char),
                _ => {}
            }
        };

        timeout(100);
        curs_set(CURSOR_VISIBILITY::CURSOR_INVISIBLE);

        let new_path = input.trim().to_string();
        if !confirmed || new_path.is_empty() {
            self.set_status("Edit cancelled", STATUS_SHORT);
            return;
        }

        let exists = Path::new(&new_path).is_dir();
        if self.selected_row == 0 {
            self.config.btr_pool_dir = new_path;
        } else {
            self.config.snapshots_dir = new_path;
        }
        // Whoever types a path wants it used
        let mut updated = format!("Updated {}", field_name);
        if self.config.use_btrbk_conf {
            self.config.use_btrbk_conf = false;
            updated += ", volumes no longer from btrbk.conf";
        }
        self.invalidate_snapshots();

        if !self.save_config() {
            self.set_status(&format!("{} but could NOT save the config file", updated), STATUS_LONG);
        } else if exists {
            self.set_status(&updated, STATUS_MEDIUM);
        } else {
            self.set_status(&format!("{} (WARNING: path does not exist)", updated), STATUS_LONG);
        }
    }

    fn toggle_setting(&mut self) {
        let (name, toggled) = match self.selected_row {
            2 => {
                self.config.auto_cleanup = !self.config.auto_cleanup;
                ("Auto cleanup", self.config.auto_cleanup)
            }
            3 => {
                self.config.confirm_actions = !self.config.confirm_actions;
                ("Confirm actions", self.config.confirm_actions)
            }
            4 => {
                self.config.show_timestamps = !self.config.show_timestamps;
                ("Show timestamps", self.config.show_timestamps)
            }
            5 => {
                self.config.use_btrbk_conf = !self.config.use_btrbk_conf;
                self.invalidate_snapshots();
                ("Volumes from btrbk.conf", self.config.use_btrbk_conf)
            }
            _ => return,
        };
        let state = if toggled { "Yes" } else { "No" };
        if self.save_config() {
            self.set_status(&format!("{}: {}", name, state), STATUS_MEDIUM);
        } else {
            self.set_status(&format!("{}: {} (could NOT save the config file)", name, state), STATUS_LONG);
        }
    }

    fn run(&mut self) {
        curs_set(CURSOR_VISIBILITY::CURSOR_INVISIBLE);
        timeout(100);
        self.init_colors();

        loop {
            self.draw_screen();
            refresh();

            let key = getch();
            if key == ERR {
                continue;
            }
            if key_char(key) == Some('q') {
                break;
            }
            match self.screen {
                Screen::Main => self.handle_main_input(key),
                Screen::Settings => self.handle_settings_input(key),
            }
        }
    }
}

/// Checks a restored subvolume; `kind` comes from `subvolume_kind`.
fn verify_restore_success(restored_subvol: &Path, kind: SubvolumeKind) -> Result<(), String> {
    // 1. The subvolume must exist
    if !restored_subvol.exists() {
        return Err("restored subvolume is missing".to_string());
    }

    // 2. It must be a valid btrfs subvolume
    run_command(&["btrfs", "subvolume", "show", &restored_subvol.to_string_lossy()])
        .map_err(|reason| format!("restored path is not a subvolume: {}", reason))?;

    // 3. Critical files/directories, depending on the subvolume
    match kind {
        SubvolumeKind::Root => {
            for dir in ["etc", "usr", "var", "bin"] {
                if !restored_subvol.join(dir).exists() {
                    return Err(format!("restored root has no /{}", dir));
                }
            }
            for file in ["etc/fstab", "etc/passwd"] {
                if !restored_subvol.join(file).is_file() {
                    return Err(format!("restored root has no /{}", file));
                }
            }
        }
        SubvolumeKind::Home => {
            let mut entries = fs::read_dir(restored_subvol)
                .map_err(|err| format!("restored home is unreadable: {}", err))?;
            if entries.next().is_none() {
                return Err("restored home is empty".to_string());
            }
        }
        SubvolumeKind::Other => {
            // Any other subvolume (@games, @work, @custom, etc.):
            // just check that it is readable
            fs::read_dir(restored_subvol)
                .map_err(|err| format!("restored subvolume is unreadable: {}", err))?;
        }
    }

    Ok(())
}

/// btrbk output as shown on screen. Progress meters rewrite their line with
/// '\r': such a line is transient and the next one takes its place.
#[derive(Default)]
struct OutputLog {
    lines: Vec<String>,
    last_is_transient: bool,
}

impl OutputLog {
    /// Adds a line; `transient` means it ended with '\r'. Returns whether
    /// anything changed on screen.
    fn push(&mut self, text: &str, transient: bool) -> bool {
        let cleaned = clean_output_line(text);
        if cleaned.trim().is_empty() {
            // "\r\n": the newline makes the line before it permanent
            if !transient {
                self.last_is_transient = false;
            }
            return false;
        }
        if self.last_is_transient {
            self.lines.pop();
        }
        self.lines.push(cleaned);
        self.last_is_transient = transient;
        if self.lines.len() > MAX_OUTPUT_LINES {
            self.lines.remove(0);
        }
        true
    }
}

/// Reads a stream to its end, sending each line with a flag telling whether it
/// ended with '\r' (a progress update) rather than '\n'.
fn forward_stream(mut stream: impl Read, tx: &mpsc::Sender<(String, bool)>) {
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        for &byte in &chunk[..read] {
            if byte == b'\n' || byte == b'\r' {
                let text = String::from_utf8_lossy(&pending).into_owned();
                pending.clear();
                if tx.send((text, byte == b'\r')).is_err() {
                    return;
                }
            } else {
                pending.push(byte);
            }
        }
    }
    if !pending.is_empty() {
        let _ = tx.send((String::from_utf8_lossy(&pending).into_owned(), false));
    }
}

/// Strips ANSI escape sequences and control characters from a line of output.
fn clean_output_line(line: &str) -> String {
    let mut cleaned = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Skip entire ANSI sequence: ESC[ ... final_byte
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if nc.is_ascii_alphabetic() || nc == '~' {
                        break;
                    }
                }
            }
        } else if c == '\t' {
            cleaned.push(' ');
        } else if !c.is_control() {
            cleaned.push(c);
        }
    }
    cleaned
}

/// Splits "@home.20260803T0000" or "home.20260803T0000" into subvolume name
/// and timestamp. The timestamp never contains a dot, the subvolume name
/// might. A name counts as a snapshot only when what follows the last dot is
/// a btrbk timestamp: btrbk names snapshots after the subvolume, which may or
/// may not start with "@".
fn split_snapshot_name(name: &str) -> Option<(&str, &str)> {
    let (prefix, timestamp) = name.rsplit_once('.')?;
    (!prefix.is_empty() && parse_btrbk_timestamp(timestamp).is_some()).then_some((prefix, timestamp))
}

/// Groups snapshot names by subvolume: "@" first, then alphabetically, newest
/// snapshot first inside each group. Names that are not snapshots are dropped.
fn group_snapshots(names: impl Iterator<Item = String>) -> SnapshotGroups {
    let mut groups: SnapshotGroups = Vec::new();
    for name in names {
        let Some((prefix, _)) = split_snapshot_name(&name) else {
            continue;
        };
        match groups.iter_mut().find(|(existing, _)| existing == prefix) {
            Some((_, snapshots)) => snapshots.push(name),
            None => groups.push((prefix.to_string(), vec![name])),
        }
    }

    for (_, snapshots) in &mut groups {
        snapshots.sort_by(|a, b| b.cmp(a));
    }
    // "@" is a prefix of every other name, so plain ordering puts it first
    groups.sort_by(|(a, _), (b, _)| a.cmp(b));
    groups
}

/// Parses the timestamp btrbk puts in snapshot names, in any of its
/// timestamp_format flavours (short, long, long-iso), with the optional "_N"
/// suffix btrbk adds when a name is already taken.
fn parse_btrbk_timestamp(timestamp: &str) -> Option<NaiveDateTime> {
    // legacy "YYYYMMDD_HHMMSS" names: here the underscore is not a "_N" suffix
    if let Ok(dt) = NaiveDateTime::parse_from_str(timestamp, "%Y%m%d_%H%M%S") {
        return Some(dt);
    }

    let base = timestamp.split('_').next()?;
    // long-iso carries a UTC offset: the name already is local time, drop it
    let base = base.split(['+', '-']).next()?;

    match base.len() {
        8 => NaiveDate::parse_from_str(base, "%Y%m%d").ok()?.and_hms_opt(0, 0, 0),
        13 => NaiveDateTime::parse_from_str(base, "%Y%m%dT%H%M").ok(),
        15 => NaiveDateTime::parse_from_str(base, "%Y%m%dT%H%M%S").ok(),
        _ => None,
    }
}

/// Decides what a purge deletes.
///
/// The newest snapshot a target also holds is the parent for the next
/// incremental send: it survives, together with everything newer. With several
/// targets the one furthest behind decides. A subvolume with nothing in common
/// with one of them, or without targets, is skipped altogether: its chain is
/// already broken, deleting more would only force a bigger full send.
fn compute_purge_plan(groups: &[PurgeCandidates]) -> PurgePlan {
    let mut plan = PurgePlan::default();
    for PurgeCandidates { label, snapshots, targets } in groups {
        if snapshots.len() <= 1 {
            continue;
        }
        // None as soon as one target shares nothing
        let parents: Option<Vec<usize>> = targets
            .iter()
            .map(|uuids| {
                snapshots
                    .iter()
                    .rposition(|(_, uuid)| uuid.as_ref().is_some_and(|uuid| uuids.contains(uuid)))
            })
            .collect();
        // Two targets on one filesystem list the same UUIDs: no way to tell
        // which of the two holds what
        let ambiguous = targets.iter().enumerate().any(|(i, uuids)| targets[..i].contains(uuids));
        match parents.and_then(|parents| parents.into_iter().min()) {
            Some(keep_from) if !ambiguous => {
                plan.delete.extend(snapshots[..keep_from].iter().map(|(path, _)| path.clone()));
            }
            _ => plan.skipped.push(label.clone()),
        }
    }
    plan
}

/// Splits a line into words like a shell does, removing the quotes.
fn shell_split(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => {
                let escaped = chars.next().ok_or("nothing after a backslash")?;
                let word = word.get_or_insert_default();
                // between double quotes a backslash only escapes these two
                if quote.is_some() && escaped != '"' && escaped != '\\' {
                    word.push('\\');
                }
                word.push(escaped);
            }
            (None, _) if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    words.extend(word);
    Ok(words)
}

/// Sources in the output of `btrbk list config --format=raw`, which has a line
/// per source and target. Sources on other hosts are left out: they cannot be
/// restored from here.
///
/// Fails on a malformed line: dropping it could hide a target, and with it the
/// snapshots a purge must keep.
fn parse_btrbk_config(output: &str) -> Result<Vec<Source>, String> {
    let mut sources: Vec<Source> = Vec::new();
    for line in output.lines() {
        let words = shell_split(line)?;
        let fields: HashMap<&str, &str> =
            words.iter().map(|word| word.split_once('=').unwrap_or((word, ""))).collect();
        let get = |key: &str| fields.get(key).copied().unwrap_or_default();
        if fields.is_empty() || !get("source_host").is_empty() {
            continue;
        }
        let (subvolume, snapshots_dir, name) =
            (get("source_subvolume"), get("snapshot_path"), get("snapshot_name"));
        if subvolume.is_empty() || snapshots_dir.is_empty() || name.is_empty() {
            return Err(format!("unexpected btrbk output: {}", line));
        }
        let new = Source {
            subvolume: PathBuf::from(subvolume),
            snapshots_dir: PathBuf::from(snapshots_dir),
            name: name.to_string(),
            targets: Vec::new(),
        };
        let known = sources.iter().position(|source| {
            source.subvolume == new.subvolume
                && source.snapshots_dir == new.snapshots_dir
                && source.name == new.name
        });
        let index = known.unwrap_or_else(|| {
            sources.push(new);
            sources.len() - 1
        });
        if !get("target_path").is_empty() {
            sources[index].targets.push(BackupTarget {
                path: get("target_path").to_string(),
                rsh: shell_split(get("target_rsh"))?,
                kind: get("target_type").to_string(),
            });
        }
    }
    Ok(sources)
}

/// Snapshots of every source, in the order of btrbk.conf by snapshot
/// directory. `listing` holds the content of each snapshot directory.
///
/// Snapshots of a subvolume no longer in btrbk.conf are kept, next to the
/// others of their directory, as long as it is clear which pool they belong to.
fn source_groups(sources: &[Source], listing: &HashMap<PathBuf, Vec<String>>) -> Vec<SnapshotGroup> {
    let mut groups: Vec<SnapshotGroup> = Vec::new();
    let mut seen: HashSet<&Path> = HashSet::new();
    for directory in sources.iter().map(|source| source.snapshots_dir.as_path()) {
        if !seen.insert(directory) {
            continue;
        }
        let here: Vec<&Source> = sources.iter().filter(|s| s.snapshots_dir == directory).collect();
        let pool = parent_dir(&here[0].subvolume);
        let one_pool = here.iter().all(|source| parent_dir(&source.subvolume) == pool);
        let names = listing.get(directory).cloned().unwrap_or_default();
        for (name, snapshots) in group_snapshots(names.into_iter()) {
            let (subvolume, targets) = match here.iter().find(|source| source.name == name) {
                Some(source) => (source.subvolume.clone(), source.targets.clone()),
                None if one_pool => (pool.join(&name), Vec::new()),
                None => continue,
            };
            groups.push(SnapshotGroup {
                label: name.clone(),
                name,
                subvolume,
                snapshots_dir: directory.to_path_buf(),
                snapshots,
                targets,
            });
        }
    }
    if groups.iter().any(|group| group.pool() != groups[0].pool()) {
        for group in &mut groups {
            group.label = group.subvolume.display().to_string();
        }
    }
    groups
}

/// First column shown and how many fit, scrolling just enough to show the
/// selected one.
fn visible_columns(selected: usize, total: usize, width: i32) -> (usize, usize) {
    let fitting = ((width - 4) / MIN_COLUMN_WIDTH).max(0) as usize;
    let count = fitting.min(total).max(1);
    ((selected + 1).saturating_sub(count), count)
}

/// Directory holding `path`; the root directory holds itself.
fn parent_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// `path` without symlinks, or as it is when it does not exist.
fn real_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn read_mountinfo() -> String {
    fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
}

/// Names of the directories in `path`.
fn list_directories(path: &Path) -> std::io::Result<Vec<String>> {
    Ok(fs::read_dir(path)?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect())
}

/// What btrbk takes snapshots of, as btrbk itself understands its configuration.
fn btrbk_sources() -> Result<Vec<Source>, String> {
    // -n (dry run): otherwise it fails on the lockfile while a backup is running
    let output = Command::new("btrbk")
        .args(["-n", "list", "config", "--format=raw"])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("cannot run btrbk: {}", err))?;
    if !output.status.success() {
        return Err(last_line(&output.stderr).unwrap_or_else(|| "btrbk list config failed".to_string()));
    }
    let sources = parse_btrbk_config(&String::from_utf8_lossy(&output.stdout))?;
    if sources.is_empty() {
        return Err("no local subvolume configured".to_string());
    }
    Ok(sources)
}

fn groups_from_btrbk() -> Result<Vec<SnapshotGroup>, String> {
    let sources = btrbk_sources()?;
    let listing = sources
        .iter()
        // a volume that is not mounted right now has nothing to show
        .filter_map(|s| Some((s.snapshots_dir.clone(), list_directories(&s.snapshots_dir).ok()?)))
        .collect();
    Ok(source_groups(&sources, &listing))
}

/// Deletes subvolumes. Returns (deleted, failed).
fn delete_subvolumes(paths: &[PathBuf]) -> (usize, usize) {
    let deleted = paths
        .iter()
        .filter(|path| run_command(&["btrfs", "subvolume", "delete", &path.to_string_lossy()]).is_ok())
        .count();
    (deleted, paths.len() - deleted)
}

/// Deletes every .BROKEN subvolume in the pools. Returns (deleted, failed).
fn clean_broken_subvolumes(pools: &[PathBuf]) -> Result<(usize, usize), String> {
    let mut broken = Vec::new();
    for pool in pools {
        let names = list_directories(pool).map_err(|err| format!("cannot read pool directory: {}", err))?;
        broken.extend(names.iter().filter(|name| name.contains(".BROKEN")).map(|name| pool.join(name)));
    }
    Ok(delete_subvolumes(&broken))
}

/// Where the configuration may live, most wanted first. Under sudo or pkexec
/// it belongs to the user who invoked the tool, not to root: that is where
/// they create it, since sudo resets HOME to /root. `btrbk_restore` is the
/// name the directory had until 2025-09: it is still read, never written.
fn config_candidates(invoking_home: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut homes: Vec<&Path> = invoking_home.into_iter().collect();
    if let Some(home) = home
        && !homes.contains(&home)
    {
        homes.push(home);
    }
    // Never fall back on a world-writable directory: this tool runs as root
    // and the config decides which paths rename and btrfs delete act on
    if homes.is_empty() {
        homes.push(Path::new("/root"));
    }
    ["btrbk_tui", "btrbk_restore"]
        .iter()
        .flat_map(|dir| homes.iter().map(move |home| home.join(".config").join(dir).join("config.json")))
        .collect()
}

fn is_legacy_config(path: &Path) -> bool {
    path.parent().and_then(Path::file_name) == Some(OsStr::new("btrbk_restore"))
}

/// The user behind sudo or pkexec.
struct InvokingUser {
    uid: u32,
    gid: u32,
    home: PathBuf,
}

fn invoking_user() -> Option<InvokingUser> {
    let uid: u32 = std::env::var("SUDO_UID")
        .or_else(|_| std::env::var("PKEXEC_UID"))
        .ok()?
        .parse()
        .ok()?;
    if uid == 0 {
        return None;
    }
    // SAFETY: called before any thread is started; the record is copied out
    // before anything else can call into the passwd database
    unsafe {
        let entry = libc::getpwuid(uid);
        if entry.is_null() || (*entry).pw_dir.is_null() {
            return None;
        }
        let home = OsStr::from_bytes(CStr::from_ptr((*entry).pw_dir).to_bytes());
        Some(InvokingUser { uid, gid: (*entry).pw_gid, home: PathBuf::from(home) })
    }
}

/// Which btrfs filesystem `path` is on, and where, seen from its top level,
/// from the content of /proc/self/mountinfo. The same subvolume reached
/// through two mounts has the same location; two subvolumes with the same name
/// on different filesystems do not. None when `path` is not on btrfs.
fn subvolume_location(mountinfo: &str, path: &Path) -> Option<(String, PathBuf)> {
    let (mountpoint, device, root, fstype) = mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, fs) = line.split_once(" - ")?;
            let fields: Vec<&str> = mount.split_whitespace().collect();
            let unescape = |field: &str| PathBuf::from(field.replace("\\040", " "));
            let mountpoint = unescape(fields.get(4)?);
            path.starts_with(&mountpoint)
                .then(|| (mountpoint, fields[2], unescape(fields[3]), fs.split_whitespace().next()))
        })
        // the deepest mount holds the path; the last one on a mountpoint is in
        // effect, and max_by_key returns the last of equals
        .max_by_key(|(mountpoint, ..)| mountpoint.as_os_str().len())?;
    if fstype != Some("btrfs") {
        return None;
    }
    // collecting the components drops the trailing slash of an empty join
    let location = root.join(path.strip_prefix(&mountpoint).ok()?).components().collect();
    Some((device.to_string(), location))
}

/// Root and home are what is mounted on / and /home, whatever they are called.
/// The names "@" and "@home" count too, for a restore from a rescue system, but
/// not on a filesystem other than the running root's: there "@" is just
/// somebody's data.
///
/// Must be asked before the subvolume is moved: mountinfo follows the rename.
fn subvolume_kind(mountinfo: &str, subvolume: &Path) -> SubvolumeKind {
    let here = subvolume_location(mountinfo, subvolume);
    let root = subvolume_location(mountinfo, Path::new("/"));
    let name_counts = match (&root, &here) {
        (Some((root_device, _)), Some((device, _))) => root_device == device,
        _ => true,
    };
    for (kind, name, mountpoint) in [(SubvolumeKind::Root, "@", "/"), (SubvolumeKind::Home, "@home", "/home")] {
        if name_counts && subvolume.file_name() == Some(OsStr::new(name)) {
            return kind;
        }
        if here.is_some() && here == subvolume_location(mountinfo, Path::new(mountpoint)) {
            return kind;
        }
    }
    SubvolumeKind::Other
}

/// Why `subvolume` cannot be replaced by a swap, or None when it can. Both
/// would fail anyway, halfway through and with an obscure error.
fn restore_blocker(mountinfo: &str, subvolume: &Path, snapshots_dir: &Path) -> Option<String> {
    if snapshots_dir.starts_with(subvolume) {
        return Some(format!(
            "its snapshots are stored inside {} and would be moved away with it",
            subvolume.display()
        ));
    }
    let escaped = subvolume.to_string_lossy().replace(' ', "\\040");
    mountinfo.lines().any(|line| line.split_whitespace().nth(4) == Some(&escaped)).then(|| {
        format!(
            "{} is a mount point, use the top level of the filesystem (subvolid=5) as btrbk volume",
            subvolume.display()
        )
    })
}

/// First ssh:// target declared in a btrbk configuration, with the ssh options
/// in effect where it is declared.
fn parse_ssh_target(conf: &str) -> Option<SshTarget> {
    let mut user = None;
    let mut identity = None;
    let mut port_option = None;

    for line in conf.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
            continue;
        };
        // "no" and "default" are how btrbk.conf spells "unset"
        let option = (value != "no" && value != "default").then(|| value.to_string());
        match key {
            "ssh_user" => user = option,
            "ssh_identity" => identity = option,
            "ssh_port" => port_option = option,
            "target" => {
                // both "target ssh://..." and "target send-receive ssh://..."
                let url = if value.starts_with("ssh://") { Some(value) } else { parts.next() };
                let Some(rest) = url.and_then(|url| url.strip_prefix("ssh://")) else {
                    continue;
                };
                let (hostport, path) = rest.split_once('/')?;
                // "[::1]:2222" — an IPv6 address has colons of its own
                let (host, port) = match hostport.strip_prefix('[').and_then(|h| h.split_once(']')) {
                    Some((host, after)) => (host, after.strip_prefix(':')),
                    None => match hostport.split_once(':') {
                        Some((host, port)) => (host, Some(port)),
                        None => (hostport, None),
                    },
                };
                if host.is_empty() {
                    return None;
                }
                return Some(SshTarget {
                    host: host.to_string(),
                    port: port.map(str::to_string).or(port_option),
                    path: format!("/{}", path),
                    user,
                    identity,
                });
            }
            _ => {}
        }
    }
    None
}

/// received_uuid values in the output of `btrfs subvolume list -u -R`.
fn parse_received_uuids(output: &str) -> HashSet<String> {
    let mut uuids = HashSet::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if let Some(index) = fields.iter().position(|f| *f == "received_uuid")
            && let Some(uuid) = fields.get(index + 1)
            && *uuid != "-"
        {
            uuids.insert((*uuid).to_string());
        }
    }
    uuids
}

/// UUID in the output of `btrfs subvolume show`.
fn parse_subvolume_uuid(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        // plain "UUID:" only — "Parent UUID:" and "Received UUID:" must not match
        line.trim()
            .strip_prefix("UUID:")
            .map(|value| value.trim().to_string())
    })
}

/// The target for the paths in the settings: the first ssh one in btrbk.conf.
fn target_from_conf() -> Result<BackupTarget, String> {
    let conf = fs::read_to_string(BTRBK_CONF)
        .map_err(|err| format!("cannot read {}: {}", BTRBK_CONF, err))?;
    let target = parse_ssh_target(&conf)
        .ok_or_else(|| format!("no ssh target in {}", BTRBK_CONF))?;

    let mut rsh = vec!["ssh".to_string()];
    for (option, value) in [("-p", target.port), ("-l", target.user), ("-i", target.identity)] {
        if let Some(value) = value {
            rsh.extend([option.to_string(), value]);
        }
    }
    rsh.push(target.host);
    Ok(BackupTarget { path: target.path, rsh, kind: "send-receive".to_string() })
}

/// received_uuid of every subvolume present on a backup target.
///
/// Fails when the target is not reachable: the caller must then refuse to
/// purge, since it cannot tell which snapshot is still needed as parent for
/// the next incremental send.
fn received_uuids(target: &BackupTarget) -> Result<HashSet<String>, String> {
    if target.kind != "send-receive" {
        return Ok(HashSet::new()); // raw images: nothing to compare, the subvolume is skipped
    }

    let mut command = match target.rsh.split_first() {
        Some((ssh, args)) => {
            let quoted_path = target.path.replace('\'', r"'\''");
            let mut command = Command::new(ssh);
            command
                .args(["-o", "ConnectTimeout=10", "-o", "BatchMode=yes"])
                .args(args)
                .arg(format!("sudo btrfs subvolume list -u -R '{}'", quoted_path));
            command
        }
        None => {
            let mut command = Command::new("btrfs");
            command.args(["subvolume", "list", "-u", "-R", &target.path]);
            command
        }
    };
    let unreachable = |reason: String| format!("backup target {} unreachable: {}", target.path, reason);
    let output = command.stdin(Stdio::null()).output().map_err(|err| unreachable(err.to_string()))?;
    if !output.status.success() {
        return Err(unreachable(
            last_line(&output.stderr).unwrap_or_else(|| format!("command failed ({})", output.status)),
        ));
    }

    Ok(parse_received_uuids(&String::from_utf8_lossy(&output.stdout)))
}

/// UUID of a local subvolume, or None if it cannot be read.
fn local_subvolume_uuid(path: &Path) -> Option<String> {
    let output = Command::new("btrfs")
        .args(["subvolume", "show"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_subvolume_uuid(&String::from_utf8_lossy(&output.stdout))
}

/// Whether a file may run as a root hook: a regular, executable file owned by
/// root that nobody else can write.
fn hook_allowed(uid: u32, mode: u32, is_file: bool) -> bool {
    is_file && uid == 0 && mode & 0o022 == 0 && mode & 0o100 != 0
}

/// Names run-parts skips: hidden files and editor or package manager leftovers.
fn hook_name_allowed(name: &str) -> bool {
    !name.starts_with('.')
        && !name.ends_with('~')
        && ![".bak", ".dpkg-new", ".dpkg-old", ".pacnew", ".pacsave", ".swp"].iter().any(|ext| name.ends_with(ext))
}

/// The hooks to run, in name order. A directory root does not own, or that
/// others can write, yields none.
fn post_change_hooks(dir: &Path) -> Vec<PathBuf> {
    let dir_ok = fs::metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0);
    if !dir_ok {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut hooks: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(hook_name_allowed))
        .map(|e| e.path())
        // metadata follows a symlink: what runs is the target, check that
        .filter(|path| fs::metadata(path).is_ok_and(|m| hook_allowed(m.uid(), m.mode(), m.is_file())))
        .collect();
    hooks.sort();
    hooks
}

/// Last non-empty line of a command's output, cleaned for display.
fn last_line(output: &[u8]) -> Option<String> {
    String::from_utf8_lossy(output)
        .lines()
        .rev()
        .map(clean_output_line)
        .map(|line| line.trim().to_string())
        .find(|line| !line.is_empty())
}

/// Runs a command silently. On failure the error is the last line it wrote to
/// stderr, so the interface can say why.
fn run_command(cmd: &[&str]) -> Result<(), String> {
    let output = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| format!("cannot run {}: {}", cmd[0], err))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(last_line(&output.stderr).unwrap_or_else(|| format!("{} failed ({})", cmd[0], output.status)))
    }
}

/// Lowercase ASCII letter for a key code, if it is one.
fn key_char(key: i32) -> Option<char> {
    u8::try_from(key)
        .ok()
        .filter(u8::is_ascii_alphabetic)
        .map(|byte| byte.to_ascii_lowercase() as char)
}

/// Truncates a string to `max_chars` characters, respecting UTF-8 boundaries.
/// Avoids the panics of byte slicing (`&s[..n]`) on multibyte characters.
fn truncate_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Writes `text` at (y, x), clipped at the right edge. Off-screen coordinates
/// are ignored: no drawing can panic or wrap, whatever the terminal size.
fn put(y: i32, x: i32, text: &str) {
    let (height, width) = get_max_yx();
    if y < 0 || x < 0 || y >= height || x >= width {
        return;
    }
    mvaddstr(y, x, &truncate_str(text, (width - x) as usize));
}

fn put_centered(y: i32, text: &str) {
    let (_, width) = get_max_yx();
    put(y, ((width - text.chars().count() as i32) / 2).max(0), text);
}

fn put_separator(y: i32) {
    let (_, width) = get_max_yx();
    put(y, 0, &"-".repeat(width.max(0) as usize));
}

/// Redraws the output area with the last `height` lines available.
/// Clears the whole area first, so no leftovers remain while scrolling.
fn render_output_area(lines: &[String], start_y: i32, height: i32) {
    let (_, width) = get_max_yx();
    let blank = " ".repeat(width.max(0) as usize);
    for row in 0..height {
        put(start_y + row, 0, &blank);
    }
    let first = lines.len().saturating_sub(height.max(0) as usize);
    for (idx, line) in lines[first..].iter().enumerate() {
        put(start_y + idx as i32, 0, line);
    }
}

fn get_max_yx() -> (i32, i32) {
    let mut max_y = 0;
    let mut max_x = 0;
    getmaxyx(stdscr(), &mut max_y, &mut max_x);
    (max_y, max_x)
}

/// Prints what a purge would delete, without deleting anything.
fn print_purge_plan(config_file: Option<PathBuf>) -> i32 {
    let app = App::new(config_file);
    match app.plan_purge() {
        Ok(plan) => {
            if plan.delete.is_empty() {
                println!("Nothing to purge.");
            }
            for path in &plan.delete {
                println!("would delete  {}", path.display());
            }
            for label in &plan.skipped {
                println!("skipped       {} (no snapshot in common with the backup target)", label);
            }
            0
        }
        Err(reason) => {
            eprintln!("Error: {}", reason);
            1
        }
    }
}

fn main() {
    let mut purge_plan = false;
    let mut config_file = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--purge-plan" => purge_plan = true,
            "--config" | "-c" => match args.next() {
                Some(path) => config_file = Some(PathBuf::from(path)),
                None => {
                    eprintln!("Error: {} needs a file (try --help)", arg);
                    std::process::exit(2);
                }
            },
            "--version" | "-V" => {
                println!("btrbk_tui {}", VERSION);
                return;
            }
            "--help" | "-h" => {
                println!("btrbk_tui {} - restore Btrfs snapshots created with btrbk\n", VERSION);
                println!("Usage: sudo btrbk_tui [OPTION]...\n");
                println!("  -c, --config FILE  use FILE as configuration (default: ~/.config/btrbk_tui/config.json");
                println!("                     of the user who ran sudo)");
                println!("  --purge-plan       show what Purge OLD would delete, then exit");
                println!("  -V, --version      show the version");
                println!("  -h, --help         show this help");
                return;
            }
            other => {
                eprintln!("Error: unknown option '{}' (try --help)", other);
                std::process::exit(2);
            }
        }
    }

    // Check for root privileges
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("Error: This tool requires root privileges.");
        eprintln!("Please run with sudo.");
        std::process::exit(1);
    }

    if purge_plan {
        std::process::exit(print_purge_plan(config_file));
    }

    // A panic inside curses would leave the terminal unusable and the message
    // unreadable: leave curses first, then print
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        endwin();
        default_hook(info);
    }));

    // Initialize ncurses
    setlocale(LcCategory::all, "");
    initscr();
    cbreak();
    noecho();
    keypad(stdscr(), true);
    // Without this ESC is only recognised after a full second
    set_escdelay(25);

    // Create and run the TUI app
    let mut app = App::new(config_file);
    app.run();

    // Cleanup
    endwin();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_must_be_root_owned_and_private() {
        assert!(hook_allowed(0, 0o100755, true));
        assert!(hook_allowed(0, 0o100700, true));
        assert!(!hook_allowed(1000, 0o100755, true), "owned by a user");
        assert!(!hook_allowed(0, 0o100775, true), "group-writable");
        assert!(!hook_allowed(0, 0o100757, true), "world-writable");
        assert!(!hook_allowed(0, 0o100644, true), "not executable");
        assert!(!hook_allowed(0, 0o040755, false), "a directory");
        assert!(hook_name_allowed("50-btrbk-nas-push-uuids"));
        assert!(!hook_name_allowed(".hidden"));
        assert!(!hook_name_allowed("hook~"));
        assert!(!hook_name_allowed("hook.pacnew"));
    }

    const CONF: &str = "\
transaction_log            /var/log/btrbk.log
ssh_identity /etc/btrbk/ssh/id_ed25519
volume /mnt/btr_pool
  target ssh://10.0.0.1:2222/mnt/backup/host-btrfs
  subvolume @
ssh_user backup
";

    #[test]
    fn ssh_target_is_the_first_one_with_the_options_before_it() {
        assert_eq!(
            parse_ssh_target(CONF),
            Some(SshTarget {
                host: "10.0.0.1".to_string(),
                port: Some("2222".to_string()),
                path: "/mnt/backup/host-btrfs".to_string(),
                // declared after the target: not in effect for it
                user: None,
                identity: Some("/etc/btrbk/ssh/id_ed25519".to_string()),
            })
        );
        assert_eq!(parse_ssh_target("volume /mnt/btr_pool\n  subvolume @\n"), None);
        assert_eq!(parse_ssh_target("target /mnt/local/backup\n"), None);
    }

    #[test]
    fn ssh_target_handles_ports_ipv6_and_target_types() {
        let target = parse_ssh_target("ssh_port 2200\ntarget send-receive ssh://nas.example/backup\n").unwrap();
        assert_eq!((target.host.as_str(), target.port.as_deref()), ("nas.example", Some("2200")));

        let target = parse_ssh_target("ssh_port default\ntarget ssh://[fd00::1]:2222/backup\n").unwrap();
        assert_eq!((target.host.as_str(), target.port.as_deref()), ("fd00::1", Some("2222")));

        let target = parse_ssh_target("ssh_identity no\ntarget ssh://[fd00::1]/backup\n").unwrap();
        assert_eq!((target.port, target.identity), (None, None));
    }

    #[test]
    fn received_uuids_skip_unset_ones() {
        // real `btrfs subvolume list -u -R` output, plus a row with no received_uuid
        let output = "\
ID 33457 gen 27329461 top level 257 parent_uuid 40306c4a-a7f6-b443-a247-da3f59bfc1ca received_uuid c9e62952-9e79-e041-acde-4dc9e3323826 uuid 931a0611-0769-404a-9a79-fddbcc070729 path backup/host-btrfs/@games.20260803T0000
ID 33426 gen 27325696 top level 257 parent_uuid cef19314-dc70-4f4b-931d-8a470cf020b6 received_uuid 17951594-5a9d-5a43-a860-c0de8011da35 uuid 1c8dd660-a0fd-af4c-ad18-6b46f007b6ff path backup/host-btrfs/@games.20260802T1212
ID 257 gen 1 top level 5 parent_uuid - received_uuid - uuid 0ed5ab3d-732e-4544-8522-10abc449a27b path backup
";
        let uuids = parse_received_uuids(output);
        assert_eq!(uuids.len(), 2);
        assert!(uuids.contains("c9e62952-9e79-e041-acde-4dc9e3323826"));
        assert!(uuids.contains("17951594-5a9d-5a43-a860-c0de8011da35"));
    }

    #[test]
    fn subvolume_uuid_ignores_parent_and_received() {
        // "Parent UUID" comes first in real output: a sloppy match would return it
        let output = "\
/mnt/btr_pool/btrbk_snapshots/@games.20260803T0000
\tName: \t\t\t@games.20260803T0000
\tUUID: \t\t\tc9e62952-9e79-e041-acde-4dc9e3323826
\tParent UUID: \t\tf914faf4-aae8-484b-90d4-dae5b2d6088a
\tReceived UUID: \t\t-
";
        assert_eq!(
            parse_subvolume_uuid(output).as_deref(),
            Some("c9e62952-9e79-e041-acde-4dc9e3323826")
        );
        assert_eq!(parse_subvolume_uuid("no uuid here\n"), None);
    }

    #[test]
    fn snapshot_names_split_at_the_last_dot() {
        assert_eq!(split_snapshot_name("@home.20260803T0000"), Some(("@home", "20260803T0000")));
        assert_eq!(split_snapshot_name("@.20260803T0000_1"), Some(("@", "20260803T0000_1")));
        assert_eq!(split_snapshot_name("@my.data.20260803"), Some(("@my.data", "20260803")));
        // btrbk's default naming: the subvolume name, with or without "@"
        assert_eq!(split_snapshot_name("home.20250901T0800"), Some(("home", "20250901T0800")));
        assert_eq!(split_snapshot_name("home"), None);
        assert_eq!(split_snapshot_name("@home."), None);
        assert_eq!(split_snapshot_name(".20250901T0800"), None);
        // a dot alone does not make a snapshot: what follows must be a timestamp
        assert_eq!(split_snapshot_name("scripts.d"), None);
        assert_eq!(split_snapshot_name("prune_snapshots_keep_parent.sh"), None);
        assert_eq!(split_snapshot_name("@home.BROKEN"), None);
    }

    #[test]
    fn config_belongs_to_the_user_behind_sudo() {
        let candidates = config_candidates(Some(Path::new("/home/user")), Some(Path::new("/root")));
        let expected = [
            "/home/user/.config/btrbk_tui/config.json",
            "/root/.config/btrbk_tui/config.json",
            "/home/user/.config/btrbk_restore/config.json",
            "/root/.config/btrbk_restore/config.json",
        ];
        assert_eq!(candidates, expected.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert!(is_legacy_config(&candidates[2]));
        assert!(!is_legacy_config(&candidates[0]));

        // plain root login: no duplicates, and never a world-writable fallback
        assert_eq!(config_candidates(None, Some(Path::new("/root"))).len(), 2);
        assert_eq!(config_candidates(None, None)[0], PathBuf::from("/root/.config/btrbk_tui/config.json"));
    }

    const MOUNTINFO: &str = r"
23 1 0:21 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,subvol=/root
24 23 0:21 /old /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/old
25 23 0:21 / /mnt/pool rw,relatime shared:3 - btrfs /dev/nvme0n1p2 rw,subvolid=5
26 23 0:22 / /tmp rw shared:4 - tmpfs tmpfs rw
27 24 0:21 /home /home rw,relatime shared:5 - btrfs /dev/nvme0n1p2 rw,subvol=/home
28 23 0:23 / /mnt/my\040disk rw,relatime shared:6 - btrfs /dev/sda1 rw,subvolid=5
";

    #[test]
    fn subvolumes_are_located_from_the_top_level() {
        let at = |path: &str| subvolume_location(MOUNTINFO, Path::new(path));
        let on = |device: &str, path: &str| Some((device.to_string(), PathBuf::from(path)));
        // compared as text: Path equality ignores a trailing slash
        assert_eq!(at("/").unwrap().1.to_str(), Some("/root"));
        assert_eq!(at("/"), on("0:21", "/root"));
        assert_eq!(at("/mnt/pool"), on("0:21", "/"));
        assert_eq!(at("/mnt/pool/root"), at("/"));
        // mounted twice: the later mount hides the earlier one
        assert_eq!(at("/home"), on("0:21", "/home"));
        assert_eq!(at("/mnt/my disk/home"), on("0:23", "/home"));
        // a name that merely starts like a mountpoint is not below it
        assert_eq!(at("/mnt/pool2"), on("0:21", "/root/mnt/pool2"));
        assert_eq!(at("/tmp/x"), None);
    }

    #[test]
    fn root_and_home_are_what_is_mounted_there() {
        let kind = |path: &str| subvolume_kind(MOUNTINFO, Path::new(path));
        assert_eq!(kind("/mnt/pool/root"), SubvolumeKind::Root);
        assert_eq!(kind("/mnt/pool/home"), SubvolumeKind::Home);
        assert_eq!(kind("/mnt/pool/@"), SubvolumeKind::Root);
        assert_eq!(kind("/mnt/pool/@home"), SubvolumeKind::Home);
        assert_eq!(kind("/mnt/pool/games"), SubvolumeKind::Other);
        // same names on another filesystem: neither root nor home
        for name in ["root", "home", "@", "@home"] {
            assert_eq!(kind(&format!("/mnt/my disk/{}", name)), SubvolumeKind::Other);
        }
        // rescue system, / is not btrfs: only the names are left
        assert_eq!(subvolume_kind("", Path::new("/mnt/pool/@")), SubvolumeKind::Root);
        assert_eq!(subvolume_kind("", Path::new("/mnt/pool/root")), SubvolumeKind::Other);
    }

    #[test]
    fn restores_that_cannot_work_are_blocked() {
        let blocker = |subvolume: &str, snapshots_dir: &str| {
            restore_blocker(MOUNTINFO, Path::new(subvolume), Path::new(snapshots_dir))
        };
        assert_eq!(blocker("/mnt/pool/home", "/mnt/pool/snapshots"), None);
        assert_eq!(blocker("/mnt/pool/home", "/mnt/pool/home.snapshots"), None);
        assert!(blocker("/mnt/pool/home", "/mnt/pool/home/.snapshots").unwrap().contains("inside"));
        assert!(blocker("/home", "/snapshots").unwrap().contains("mount point"));
        assert!(blocker("/mnt/my disk", "/snapshots").unwrap().contains("mount point"));
    }

    // output of `btrbk list config --format=raw` (0.32), with the fields that matter
    const BTRBK_RAW: &str = r#"
format="config" source_host='' source_subvolume='/mnt/a/@' snapshot_path='/mnt/a/snaps' snapshot_name='@' target_path='/backup/a' target_type='send-receive' target_rsh='ssh -p 2222 -i '\''/etc/btrbk/my key'\'' backup@nas.example'
format="config" source_host='' source_subvolume='/mnt/a/rootfs' snapshot_path='/mnt/a/snaps' snapshot_name='root' target_path='/backup/a' target_type='send-receive' target_rsh='ssh nas.example'
format="config" source_host='' source_subvolume='/mnt/a/rootfs' snapshot_path='/mnt/a/snaps' snapshot_name='root' target_path='/mnt/usb' target_type='raw' target_rsh=''
format="config" source_host='' source_subvolume='/mnt/b/data/home' snapshot_path='/mnt/b/snaps' snapshot_name='home' target_path='' target_type='' target_rsh=''
format="config" source_host='other.example' source_subvolume='/mnt/c/x' snapshot_path='/mnt/c/snaps' snapshot_name='x' target_path='' target_type='' target_rsh=''
"#;

    #[test]
    fn sources_collect_their_targets() {
        let target = |path: &str, rsh: &[&str], kind: &str| BackupTarget {
            path: path.to_string(),
            rsh: rsh.iter().map(|word| word.to_string()).collect(),
            kind: kind.to_string(),
        };
        let source = |subvolume: &str, snapshots_dir: &str, name: &str, targets| Source {
            subvolume: PathBuf::from(subvolume),
            snapshots_dir: PathBuf::from(snapshots_dir),
            name: name.to_string(),
            targets,
        };
        let key = ["ssh", "-p", "2222", "-i", "/etc/btrbk/my key", "backup@nas.example"];
        assert_eq!(
            parse_btrbk_config(BTRBK_RAW).unwrap(),
            [
                source("/mnt/a/@", "/mnt/a/snaps", "@", vec![target("/backup/a", &key, "send-receive")]),
                source(
                    "/mnt/a/rootfs",
                    "/mnt/a/snaps",
                    "root",
                    vec![
                        target("/backup/a", &["ssh", "nas.example"], "send-receive"),
                        target("/mnt/usb", &[], "raw"),
                    ],
                ),
                source("/mnt/b/data/home", "/mnt/b/snaps", "home", vec![]),
            ]
        );
        assert_eq!(parse_btrbk_config("").unwrap(), []);
        // never drop a line silently: it could be a target
        assert!(parse_btrbk_config("source_subvolume='/mnt/a").is_err());
        assert!(parse_btrbk_config("something else").is_err());
    }

    #[test]
    fn groups_span_volumes() {
        let sources = parse_btrbk_config(BTRBK_RAW).unwrap();
        let listing = |dirs: &[(&str, &[&str])]| -> HashMap<PathBuf, Vec<String>> {
            dirs.iter()
                .map(|(dir, names)| (PathBuf::from(dir), names.iter().map(|n| n.to_string()).collect()))
                .collect()
        };
        let groups = source_groups(
            &sources,
            &listing(&[
                ("/mnt/a/snaps", &["root.20260801", "root.20260802", "@.20260801", "gone.20260801"]),
                ("/mnt/b/snaps", &["home.20260801"]),
            ]),
        );
        let summary: Vec<(&str, &str, &str, usize)> = groups
            .iter()
            .map(|g| (g.name.as_str(), g.subvolume.to_str().unwrap(), g.label.as_str(), g.targets.len()))
            .collect();
        assert_eq!(
            summary,
            [
                ("@", "/mnt/a/@", "/mnt/a/@", 1),
                // no longer in btrbk.conf: still restorable, never purged
                ("gone", "/mnt/a/gone", "/mnt/a/gone", 0),
                // snapshot_name: the subvolume to replace is not called like its snapshots
                ("root", "/mnt/a/rootfs", "/mnt/a/rootfs", 2),
                ("home", "/mnt/b/data/home", "/mnt/b/data/home", 0),
            ]
        );
        assert_eq!(groups[2].snapshots, ["root.20260802", "root.20260801"]);

        // a single pool needs no paths to tell its subvolumes apart
        let groups = source_groups(&sources, &listing(&[("/mnt/a/snaps", &["@.20260801"])]));
        assert_eq!(groups.iter().map(|g| g.label.as_str()).collect::<Vec<_>>(), ["@"]);
    }

    #[test]
    fn columns_scroll_when_they_do_not_fit() {
        assert_eq!(visible_columns(0, 3, 80), (0, 3));
        assert_eq!(visible_columns(2, 6, 80), (0, 3));
        assert_eq!(visible_columns(5, 6, 80), (3, 3));
        assert_eq!(visible_columns(1, 2, 10), (1, 1));
        assert_eq!(visible_columns(0, 0, 80), (0, 1));
    }

    #[test]
    fn a_config_without_the_switch_keeps_its_paths() {
        let old: Config = serde_json::from_str(r#"{"btr_pool_dir": "/data"}"#).unwrap();
        assert_eq!((old.btr_pool_dir.as_str(), old.use_btrbk_conf), ("/data", false));
        assert!(old.confirm_actions, "other missing fields take the defaults");
        assert!(Config::default().use_btrbk_conf);
    }

    #[test]
    fn groups_put_root_first_and_newest_on_top() {
        let names = [
            "@home.20260801T0000",
            "@games.20260801T0000",
            "@.20260801T0000",
            "@home.20260803T0000",
            "@home.20260802T0000",
            "not_a_snapshot",
            // a subvolume really called @root is its own group, never "@"
            "@root.20260801T0000",
        ];
        let groups = group_snapshots(names.iter().map(|name| name.to_string()));
        let prefixes: Vec<&str> = groups.iter().map(|(prefix, _)| prefix.as_str()).collect();
        assert_eq!(prefixes, ["@", "@games", "@home", "@root"]);
        assert_eq!(
            groups[2].1,
            ["@home.20260803T0000", "@home.20260802T0000", "@home.20260801T0000"]
        );
    }

    #[test]
    fn timestamps_in_every_btrbk_format() {
        let at = |y, m, d, h, min, s| NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, min, s);
        assert_eq!(parse_btrbk_timestamp("20260803"), at(2026, 8, 3, 0, 0, 0));
        assert_eq!(parse_btrbk_timestamp("20260803T1405"), at(2026, 8, 3, 14, 5, 0));
        assert_eq!(parse_btrbk_timestamp("20260803T1405_2"), at(2026, 8, 3, 14, 5, 0));
        assert_eq!(parse_btrbk_timestamp("20260803T140559+0200"), at(2026, 8, 3, 14, 5, 59));
        assert_eq!(parse_btrbk_timestamp("20260803T140559-0500_1"), at(2026, 8, 3, 14, 5, 59));
        assert_eq!(parse_btrbk_timestamp("20260803_140559"), at(2026, 8, 3, 14, 5, 59));
        assert_eq!(parse_btrbk_timestamp("BROKEN"), None);
        assert_eq!(parse_btrbk_timestamp("20261399"), None);
    }

    fn candidates(label: &str, snapshots: &[(&str, Option<&str>)], targets: &[&[&str]]) -> PurgeCandidates {
        PurgeCandidates {
            label: label.to_string(),
            snapshots: snapshots
                .iter()
                .map(|(name, uuid)| (PathBuf::from(name), uuid.map(str::to_string)))
                .collect(),
            targets: targets.iter().map(|uuids| uuids.iter().map(|u| u.to_string()).collect()).collect(),
        }
    }

    const HOME: [(&str, Option<&str>); 4] =
        [("@home.1", Some("u0")), ("@home.2", Some("u1")), ("@home.3", Some("u2")), ("@home.4", Some("u3"))];

    #[test]
    fn purge_keeps_the_parent_and_everything_newer() {
        // @home.3 is the newest one on the target: the parent
        let plan = compute_purge_plan(&[candidates("@home", &HOME, &[&["u1", "u2"]])]);
        assert_eq!(plan.delete, [PathBuf::from("@home.1"), PathBuf::from("@home.2")]);
        assert!(plan.skipped.is_empty());
    }

    #[test]
    fn purge_follows_the_target_furthest_behind() {
        let plan = compute_purge_plan(&[candidates("@home", &HOME, &[&["u1", "u2"], &["u1"]])]);
        assert_eq!(plan.delete, [PathBuf::from("@home.1")]);

        let hopeless: [&[&[&str]]; 3] = [
            &[],                // no target at all
            &[&["u2"], &[]],    // one of them shares nothing
            &[&["u2"], &["u2"]], // same filesystem: cannot tell which one holds it
        ];
        for targets in hopeless {
            let plan = compute_purge_plan(&[candidates("@home", &HOME, targets)]);
            assert!(plan.delete.is_empty());
            assert_eq!(plan.skipped, ["@home"]);
        }
    }

    #[test]
    fn purge_never_touches_a_broken_chain() {
        let groups = |target: &[&str]| {
            [
                // nothing in common with the target
                candidates("@games", &[("@games.1", Some("u1")), ("@games.2", Some("u2"))], &[target]),
                // uuid unreadable: treated as not on the target
                candidates("@home", &[("@home.1", None), ("@home.2", None)], &[target]),
                // the parent is the oldest: nothing precedes it
                candidates("@", &[("@.1", Some("u9")), ("@.2", Some("u4"))], &[target]),
                // a single snapshot is never a candidate
                candidates("@log", &[("@log.1", Some("u5"))], &[target]),
            ]
        };
        let plan = compute_purge_plan(&groups(&["u9"]));
        assert!(plan.delete.is_empty());
        assert_eq!(plan.skipped, ["@games", "@home"]);

        assert!(compute_purge_plan(&groups(&[])).delete.is_empty());
    }

    #[test]
    fn output_lines_lose_ansi_and_control_characters() {
        assert_eq!(clean_output_line("\x1b[1;32mdone\x1b[0m"), "done");
        assert_eq!(clean_output_line("a\tb\x07c"), "a bc");
        assert_eq!(clean_output_line("naïve café"), "naïve café");
    }

    #[test]
    fn progress_updates_replace_each_other() {
        let mut log = OutputLog::default();
        log.push("Creating snapshot", false);
        log.push("10MiB 0:00:01", true);
        log.push("20MiB 0:00:02", true);
        assert_eq!(log.lines, ["Creating snapshot", "20MiB 0:00:02"]);

        // "\r\n" ends the meter: its last state stays on screen
        assert!(!log.push("", false));
        log.push("next subvolume", false);
        assert_eq!(log.lines, ["Creating snapshot", "20MiB 0:00:02", "next subvolume"]);
    }

    #[test]
    fn streams_are_split_on_both_line_endings() {
        let (tx, rx) = mpsc::channel();
        forward_stream(&b"one\ntwo\rthree\r\nlast"[..], &tx);
        drop(tx);
        let received: Vec<(String, bool)> = rx.iter().collect();
        let expected = [("one", false), ("two", true), ("three", true), ("", false), ("last", false)];
        assert_eq!(received.len(), expected.len());
        for ((text, transient), (want_text, want_transient)) in received.iter().zip(expected) {
            assert_eq!((text.as_str(), *transient), (want_text, want_transient));
        }
    }

    #[test]
    fn key_char_folds_case_and_ignores_special_keys() {
        assert_eq!(key_char('S' as i32), Some('s'));
        assert_eq!(key_char('q' as i32), Some('q'));
        assert_eq!(key_char(KEY_UP), None);
        assert_eq!(key_char(ERR), None);
        assert_eq!(key_char('1' as i32), None);
    }
}

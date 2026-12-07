#!/usr/bin/env python3
"""
BTRBK Restore Tool - Professional TUI Version
A professional terminal user interface for restoring Btrfs snapshots created with btrbk.
"""

import contextlib
import curses
import json
import locale
import os
import pwd
import re
import select
import shlex
import signal
import subprocess
import sys
import time
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

VERSION = "2.11.0"

# btrbk configuration, read to discover the backup target when the paths come
# from the settings
BTRBK_CONF = "/etc/btrbk/btrbk.conf"
# Programs run after the snapshots change (purge, btrbk run), in name order
# like run-parts. Root-owned on purpose: the tool runs as root, and a hook read
# from the user's configuration would let that user run anything as root.
# btrbk-nas uses one to tell the NAS which snapshots this PC holds.
POST_CHANGE_DIR = Path("/etc/btrbk_tui/post-change.d")

# Default configuration
DEFAULT_CONFIG = {
    "btr_pool_dir": "/mnt/btr_pool",
    "snapshots_dir": "/mnt/btr_pool/btrbk_snapshots",
    "auto_cleanup": False,
    "confirm_actions": True,
    "show_timestamps": True,
    "theme": "default",
    # Take volumes, snapshot directories and targets from btrbk.conf instead of
    # the two paths above. A configuration file written before this existed
    # means "no": whoever set the paths keeps them (see Config.load)
    "use_btrbk_conf": True,
}

# Settings screen entries, in display order
SETTINGS = [
    ("BTR Pool Directory", "btr_pool_dir"),
    ("Snapshots Directory", "snapshots_dir"),
    ("Auto Cleanup .BROKEN", "auto_cleanup"),
    ("Confirm Actions", "confirm_actions"),
    ("Show Timestamps", "show_timestamps"),
    ("Volumes From btrbk.conf", "use_btrbk_conf"),
]

# Not used while the volumes come from btrbk.conf; editing one turns that off
PATH_SETTINGS = ("btr_pool_dir", "snapshots_dir")

# Columns narrower than this cannot show a snapshot name: scroll instead
MIN_COLUMN_WIDTH = 22

KEY_ESC = 27
ENTER_KEYS = (curses.KEY_ENTER, 10, 13)
BACKSPACE_KEYS = (curses.KEY_BACKSPACE, 127, 8)

# How long status messages stay on screen, in seconds
STATUS_SHORT = 3
STATUS_MEDIUM = 5
STATUS_LONG = 10
STATUS_RESULT = 15
STATUS_CRITICAL = 60

# Lines of btrbk output kept in memory while creating snapshots
MAX_OUTPUT_LINES = 1000

ANSI_SEQUENCE = re.compile(r"\x1b\[[^A-Za-z~]*[A-Za-z~]?|\x1b")


# --- pure helpers (covered by tests/parsing_test.py) -------------------------

def clean_output_line(line: str) -> str:
    """Strip ANSI escape sequences and control characters from a line of output."""
    line = ANSI_SEQUENCE.sub("", line).replace("\t", " ")
    return "".join(c for c in line if c.isprintable())


def split_snapshot_name(name: str) -> tuple[str, str] | None:
    """Split "@home.20260803T0000" or "home.20260803T0000" into subvolume name and timestamp.

    The timestamp never contains a dot, the subvolume name might. A name
    counts as a snapshot only when what follows the last dot is a btrbk
    timestamp: btrbk names snapshots after the subvolume, which may or may
    not start with "@".
    """
    prefix, dot, timestamp = name.rpartition(".")
    if not dot or not prefix or parse_btrbk_timestamp(timestamp) is None:
        return None
    return prefix, timestamp


def group_snapshots(names) -> list[tuple[str, list[str]]]:
    """Group snapshot names by subvolume.

    "@" comes first, then alphabetically; inside a group the newest snapshot is
    first. Names that are not snapshots are dropped.
    """
    groups: dict[str, list[str]] = {}
    for name in names:
        parts = split_snapshot_name(name)
        if parts:
            groups.setdefault(parts[0], []).append(name)
    # "@" is a prefix of every other name, so plain ordering puts it first
    return [(prefix, sorted(groups[prefix], reverse=True)) for prefix in sorted(groups)]


def parse_btrbk_timestamp(timestamp: str) -> datetime | None:
    """Parse the timestamp btrbk puts in snapshot names.

    Understands every timestamp_format flavour (short, long, long-iso) and the
    "_N" suffix btrbk adds when a name is already taken.
    """
    # legacy "YYYYMMDD_HHMMSS" names: here the underscore is not a "_N" suffix
    with contextlib.suppress(ValueError):
        return datetime.strptime(timestamp, "%Y%m%d_%H%M%S")

    # drop the "_N" suffix, then the UTC offset long-iso carries: the name
    # already is local time
    base = re.split(r"[_+-]", timestamp, maxsplit=1)[0]

    formats = {8: "%Y%m%d", 13: "%Y%m%dT%H%M", 15: "%Y%m%dT%H%M%S"}
    fmt = formats.get(len(base))
    if fmt is None:
        return None
    try:
        return datetime.strptime(base, fmt)
    except ValueError:
        return None


def config_candidates(invoking_home: Path | None, home: Path | None) -> list[Path]:
    """Where the configuration may live, most wanted first.

    Under sudo or pkexec it belongs to the user who invoked the tool, not to
    root: that is where they create it, since sudo resets HOME to /root.
    "btrbk_restore" is the name the directory had until 2025-09: it is still
    read, never written.
    """
    homes = [invoking_home] if invoking_home else []
    if home and home not in homes:
        homes.append(home)
    # Never fall back on a world-writable directory: this tool runs as root
    # and the config decides which paths rename and btrfs delete act on
    if not homes:
        homes.append(Path("/root"))
    return [h / ".config" / d / "config.json" for d in ("btrbk_tui", "btrbk_restore") for h in homes]


def is_legacy_config(path: Path) -> bool:
    return path.parent.name == "btrbk_restore"


@dataclass
class InvokingUser:
    """The user behind sudo or pkexec."""

    uid: int
    gid: int
    home: Path


def invoking_user() -> InvokingUser | None:
    try:
        uid = int(os.environ.get("SUDO_UID") or os.environ["PKEXEC_UID"])
        entry = pwd.getpwuid(uid)
    except (KeyError, ValueError):
        return None
    if uid == 0:
        return None
    return InvokingUser(uid=uid, gid=entry.pw_gid, home=Path(entry.pw_dir))


def subvolume_location(mountinfo: str, path: str) -> tuple[str, str] | None:
    """Which btrfs filesystem `path` is on, and where, seen from its top level.

    Reads the content of /proc/self/mountinfo. The same subvolume reached
    through two mounts has the same location; two subvolumes with the same name
    on different filesystems do not. None when `path` is not on btrfs.
    """
    best = None
    for line in mountinfo.splitlines():
        mount, sep, fs = line.partition(" - ")
        fields = mount.split()
        if not sep or len(fields) < 5:
            continue
        root, mountpoint = (f.replace("\\040", " ") for f in fields[3:5])
        # the deepest mount holds the path; the last one on a mountpoint is in effect
        if Path(path).is_relative_to(mountpoint) and (best is None or len(mountpoint) >= len(best[0])):
            best = (mountpoint, fields[2], root, fs.split()[:1] == ["btrfs"])
    if best is None or not best[3]:
        return None
    mountpoint, device, root, _ = best
    relative = path[len(mountpoint):].strip("/")
    return device, f"{root.rstrip('/')}/{relative}".rstrip("/") or "/"


def subvolume_kind(mountinfo: str, subvolume: str) -> str:
    """"root", "home" or "other": how strictly a restore is verified.

    Root and home are what is mounted on / and /home, whatever they are called.
    The names "@" and "@home" count too, for a restore from a rescue system,
    but not on a filesystem other than the running root's: there "@" is just
    somebody's data.

    Must be asked before the subvolume is moved: mountinfo follows the rename.
    """
    here = subvolume_location(mountinfo, subvolume)
    root = subvolume_location(mountinfo, "/")
    name_counts = root is None or here is None or root[0] == here[0]
    for kind, name, mountpoint in (("root", "@", "/"), ("home", "@home", "/home")):
        if name_counts and os.path.basename(subvolume) == name:
            return kind
        if here is not None and here == subvolume_location(mountinfo, mountpoint):
            return kind
    return "other"


def restore_blocker(mountinfo: str, subvolume: str, snapshots_dir: str) -> str | None:
    """Why `subvolume` cannot be replaced by a swap, or None when it can.

    Both would fail anyway, halfway through and with an obscure error.
    """
    if Path(snapshots_dir).is_relative_to(subvolume):
        return f"its snapshots are stored inside {subvolume} and would be moved away with it"
    mountpoints = (line.split()[4:5] for line in mountinfo.splitlines())
    if [subvolume.replace(" ", "\\040")] in mountpoints:
        return f"{subvolume} is a mount point, use the top level of the filesystem (subvolid=5) as btrbk volume"
    return None


@dataclass(frozen=True)
class BackupTarget:
    """A place btrbk sends backups to."""

    path: str
    rsh: tuple[str, ...] = ()  # ssh command line up to the host; empty for a local target
    type: str = "send-receive"


@dataclass
class Source:
    """A subvolume btrbk takes snapshots of."""

    subvolume: str
    snapshots_dir: str
    name: str  # what its snapshots are called: not always the name of the subvolume
    targets: list[BackupTarget] = field(default_factory=list)


@dataclass
class SnapshotGroup:
    """The snapshots of one subvolume: a column of the main screen."""

    name: str
    subvolume: str  # what a restore replaces
    snapshots_dir: str
    snapshots: list[str]  # newest first
    targets: list[BackupTarget] = field(default_factory=list)
    label: str = ""  # the name, or the whole path when there are several pools

    @property
    def pool(self) -> str:
        return os.path.dirname(self.subvolume)


def parse_btrbk_config(output: str) -> list[Source]:
    """Sources in the output of `btrbk list config --format=raw`, a line per source and target.

    Sources on other hosts are left out: they cannot be restored from here.
    Raises ValueError on a malformed line: dropping it could hide a target, and
    with it the snapshots a purge must keep.
    """
    sources: dict[tuple[str, str, str], Source] = {}
    for line in output.splitlines():
        fields = {key: value for key, _, value in (word.partition("=") for word in shlex.split(line))}
        if not fields or fields.get("source_host"):
            continue
        key = tuple(fields.get(k, "") for k in ("source_subvolume", "snapshot_path", "snapshot_name"))
        if not all(key):
            raise ValueError(f"unexpected btrbk output: {line}")
        source = sources.setdefault(key, Source(*key))
        if fields.get("target_path"):
            source.targets.append(BackupTarget(path=fields["target_path"],
                                               rsh=tuple(shlex.split(fields.get("target_rsh", ""))),
                                               type=fields.get("target_type", "")))
    return list(sources.values())


def source_groups(sources: list[Source], listing: dict[str, list[str]]) -> list[SnapshotGroup]:
    """Snapshots of every source, in the order of btrbk.conf by snapshot directory.

    `listing` holds the content of each snapshot directory. Snapshots of a
    subvolume no longer in btrbk.conf are kept, next to the others of their
    directory, as long as it is clear which pool they belong to.
    """
    groups = []
    for directory in dict.fromkeys(s.snapshots_dir for s in sources):
        here = [s for s in sources if s.snapshots_dir == directory]
        pools = {os.path.dirname(s.subvolume) for s in here}
        for name, snapshots in group_snapshots(listing.get(directory, [])):
            source = next((s for s in here if s.name == name), None)
            if source:
                groups.append(SnapshotGroup(name, source.subvolume, directory, snapshots, source.targets))
            elif len(pools) == 1:
                groups.append(SnapshotGroup(name, os.path.join(*pools, name), directory, snapshots))
    several = len({g.pool for g in groups}) > 1
    for group in groups:
        group.label = group.subvolume if several else group.name
    return groups


def visible_columns(selected: int, total: int, width: int) -> tuple[int, int]:
    """First column shown and how many fit, scrolling just enough to show the selected one."""
    count = max(1, min(total, (width - 4) // MIN_COLUMN_WIDTH))
    return max(0, selected + 1 - count), count


@dataclass
class PurgePlan:
    """What a purge would delete, computed before touching anything."""

    delete: list[str] = field(default_factory=list)   # snapshot paths, oldest first
    skipped: list[str] = field(default_factory=list)  # subvolumes sharing nothing with a target


def compute_purge_plan(groups) -> PurgePlan:
    """Decide what a purge deletes.

    `groups` lists, per subvolume, its snapshots oldest first as (path, uuid),
    uuid being None when it could not be read, and for each of its backup
    targets the set of UUIDs found there.

    The newest snapshot a target also holds is the parent for the next
    incremental send: it survives, together with everything newer. With several
    targets the one furthest behind decides. A subvolume with nothing in common
    with one of them, or without targets, is skipped altogether: its chain is
    already broken, deleting more would only force a bigger full send.
    """
    plan = PurgePlan()
    for label, snapshots, targets in groups:
        if len(snapshots) <= 1:
            continue
        parents = [max((i for i, (_, uuid) in enumerate(snapshots) if uuid and uuid in uuids), default=None)
                   for uuids in targets]
        # Two targets on one filesystem list the same UUIDs: no way to tell
        # which of the two holds what
        ambiguous = any(uuids in targets[:i] for i, uuids in enumerate(targets))
        if not parents or None in parents or ambiguous:
            plan.skipped.append(label)
        else:
            plan.delete.extend(path for path, _ in snapshots[:min(parents)])
    return plan


@dataclass
class SshTarget:
    """Where btrbk sends its backups, as far as ssh is concerned."""

    host: str
    path: str
    port: str | None = None
    user: str | None = None
    identity: str | None = None


def parse_ssh_target(conf: str) -> SshTarget | None:
    """First ssh:// target of a btrbk configuration, with the ssh options in effect there."""
    options: dict[str, str | None] = {"ssh_user": None, "ssh_identity": None, "ssh_port": None}

    for line in conf.splitlines():
        parts = line.split()
        if len(parts) < 2:
            continue
        key, value = parts[0], parts[1]
        if key in options:
            # "no" and "default" are how btrbk.conf spells "unset"
            options[key] = None if value in {"no", "default"} else value
            continue
        if key != "target":
            continue

        # both "target ssh://..." and "target send-receive ssh://..."
        url = value if value.startswith("ssh://") else (parts[2] if len(parts) > 2 else "")
        if not url.startswith("ssh://"):
            continue
        hostport, slash, path = url[len("ssh://"):].partition("/")
        if not slash:
            return None

        # "[::1]:2222" — an IPv6 address has colons of its own
        if hostport.startswith("[") and "]" in hostport:
            host, _, after = hostport[1:].partition("]")
            port = after[1:] if after.startswith(":") else None
        else:
            host, colon, port = hostport.partition(":")
            port = port if colon else None
        if not host:
            return None

        return SshTarget(host=host, path=f"/{path}", port=port or options["ssh_port"],
                         user=options["ssh_user"], identity=options["ssh_identity"])
    return None


def parse_received_uuids(output: str) -> set[str]:
    """received_uuid values in the output of `btrfs subvolume list -u -R`."""
    uuids = set()
    for line in output.splitlines():
        parts = line.split()
        if "received_uuid" in parts:
            idx = parts.index("received_uuid")
            if idx + 1 < len(parts) and parts[idx + 1] != "-":
                uuids.add(parts[idx + 1])
    return uuids


def parse_subvolume_uuid(output: str) -> str | None:
    """UUID in the output of `btrfs subvolume show`."""
    for line in output.splitlines():
        stripped = line.strip()
        # plain "UUID:" only — "Parent UUID:" and "Received UUID:" must not match
        if stripped.startswith("UUID:"):
            fields = stripped.split()
            if len(fields) >= 2:
                return fields[1]
    return None


class OutputLog:
    """btrbk output as shown on screen.

    Progress meters rewrite their line with '\\r': such a line is transient and
    the next one takes its place.
    """

    def __init__(self):
        self.lines: list[str] = []
        self.last_is_transient = False

    def push(self, text: str, transient: bool) -> bool:
        """Add a line; `transient` means it ended with '\\r'. Returns whether the screen changed."""
        cleaned = clean_output_line(text)
        if not cleaned.strip():
            # "\r\n": the newline makes the line before it permanent
            if not transient:
                self.last_is_transient = False
            return False
        if self.last_is_transient:
            self.lines.pop()
        self.lines.append(cleaned)
        self.last_is_transient = transient
        del self.lines[:-MAX_OUTPUT_LINES]
        return True


class StreamSplitter:
    """Splits a byte stream into lines on both '\\n' and '\\r'."""

    def __init__(self):
        self.pending = b""

    def feed(self, data: bytes) -> list[tuple[str, bool]]:
        """Return the (text, ended_with_cr) lines completed by `data`."""
        lines = []
        for byte in data:
            if byte in (10, 13):
                lines.append((self.pending.decode("utf-8", "replace"), byte == 13))
                self.pending = b""
            else:
                self.pending += bytes([byte])
        return lines

    def flush(self) -> list[tuple[str, bool]]:
        """Return whatever is left when the stream ends without a line ending."""
        if not self.pending:
            return []
        rest, self.pending = self.pending, b""
        return [(rest.decode("utf-8", "replace"), False)]


def last_line(output: bytes | str) -> str | None:
    """Last non-empty line of a command's output, cleaned for display."""
    if isinstance(output, bytes):
        output = output.decode("utf-8", "replace")
    for line in reversed(output.splitlines()):
        cleaned = clean_output_line(line).strip()
        if cleaned:
            return cleaned
    return None


def hook_allowed(uid: int, mode: int, is_file: bool) -> bool:
    """Whether a file may run as a root hook: a regular, executable file owned
    by root that nobody else can write."""
    return is_file and uid == 0 and mode & 0o022 == 0 and mode & 0o100 != 0


HOOK_SKIPPED_SUFFIXES = (".bak", ".dpkg-new", ".dpkg-old", ".pacnew", ".pacsave", ".swp")


def hook_name_allowed(name: str) -> bool:
    """Names run-parts skips: hidden files and editor or package manager leftovers."""
    return not name.startswith(".") and not name.endswith("~") and not name.endswith(HOOK_SKIPPED_SUFFIXES)


def post_change_hooks(directory: Path) -> list[Path]:
    """The hooks to run, in name order. A directory root does not own, or that
    others can write, yields none."""
    try:
        info = directory.stat()
        if not directory.is_dir() or info.st_uid != 0 or info.st_mode & 0o022:
            return []
        entries = sorted(directory.iterdir())
    except OSError:
        return []
    hooks = []
    for path in entries:
        if not hook_name_allowed(path.name):
            continue
        try:
            # stat follows a symlink: what runs is the target, check that
            info = path.stat()
        except OSError:
            continue
        if hook_allowed(info.st_uid, info.st_mode, path.is_file()):
            hooks.append(path)
    return hooks


def run_command(cmd: list[str]) -> str | None:
    """Run a command silently.

    Returns None on success; on failure the last line it wrote to stderr, so
    the interface can say why.
    """
    try:
        result = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                stderr=subprocess.PIPE)
    except OSError as err:
        return f"cannot run {cmd[0]}: {err}"
    if result.returncode == 0:
        return None
    return last_line(result.stderr) or f"{cmd[0]} failed (exit {result.returncode})"


# --- configuration ------------------------------------------------------------

class Config:
    """Configuration manager for the application.

    `path` is the --config option; without it the file is looked up with
    config_candidates().
    """

    def __init__(self, path: Path | None = None):
        self.data = DEFAULT_CONFIG.copy()
        invoking = invoking_user()
        self.read_from: Path | None = None  # set when read from an old location
        if path is None:
            candidates = config_candidates(invoking.home if invoking else None, Path.home())
            found = next((c for c in candidates if c.is_file()), None)
            # An old location is read but never written: saving moves the
            # settings to the current name
            if found and not is_legacy_config(found):
                path = found
            else:
                path, self.read_from = candidates[0], found
        self.path = path
        # uid/gid to give a config written as root into the invoking user's home
        self.owner = (invoking.uid, invoking.gid) if invoking and path.is_relative_to(invoking.home) else None
        self.load()

    def load(self):
        """Load configuration from file."""
        try:
            with open(self.read_from or self.path) as f:
                saved_config = json.load(f)
            # Merge saved config with defaults (in case new keys were added)
            for key, value in saved_config.items():
                if key in DEFAULT_CONFIG:  # Only load known keys
                    self.data[key] = value
            self.data["use_btrbk_conf"] = saved_config.get("use_btrbk_conf", False)
        except Exception:
            # Missing or unreadable: use defaults
            pass

    def save(self):
        """Save configuration to file."""
        # Directories about to be created, so that they can be handed over too
        created = [d for d in self.path.parents if not d.exists()]
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            with open(self.path, 'w') as f:
                json.dump(self.data, f, indent=2)
        except Exception:
            return False
        # Written as root into the invoking user's home: give it back to them,
        # or their next edit of their own file would need root
        if self.owner:
            for p in [*created, self.path]:
                with contextlib.suppress(OSError):
                    os.chown(p, *self.owner)
        self.read_from = None
        return True

    def get(self, key: str, default=None):
        """Get configuration value."""
        return self.data.get(key, default)

    def set(self, key: str, value):
        """Set configuration value."""
        if key in DEFAULT_CONFIG:  # Only allow known keys
            self.data[key] = value
            return True
        return False


# --- snapshot operations ------------------------------------------------------

class PurgeError(Exception):
    """The purge cannot be planned: nothing must be deleted."""


class BtrbkError(Exception):
    """btrbk cannot tell its configuration."""


def read_mountinfo() -> str:
    try:
        return Path("/proc/self/mountinfo").read_text()
    except OSError:
        return ""


def list_directories(path: str) -> list[str]:
    """Names of the directories in `path`. Raises OSError."""
    return [name for name in os.listdir(path) if os.path.isdir(os.path.join(path, name))]


def btrbk_sources() -> list[Source]:
    """What btrbk takes snapshots of, as btrbk itself understands its configuration.

    Raises BtrbkError when there is no usable answer.
    """
    try:
        # -n (dry run): otherwise it fails on the lockfile while a backup is running
        result = subprocess.run(["btrbk", "-n", "list", "config", "--format=raw"],
                                stdin=subprocess.DEVNULL, capture_output=True, text=True)
    except OSError as err:
        raise BtrbkError(f"cannot run btrbk: {err}") from err
    if result.returncode != 0:
        raise BtrbkError(last_line(result.stderr) or "btrbk list config failed")
    try:
        sources = parse_btrbk_config(result.stdout)
    except ValueError as err:
        raise BtrbkError(str(err)) from err
    if not sources:
        raise BtrbkError("no local subvolume configured")
    return sources


class SnapshotManager:
    """Manager for snapshot operations."""

    def __init__(self, config: Config):
        self.config = config
        self.notice = ""  # why btrbk.conf is not being followed, when it should be

    def _groups_from_btrbk(self) -> list[SnapshotGroup]:
        """Raises BtrbkError."""
        sources = btrbk_sources()
        listing = {}
        for directory in {s.snapshots_dir for s in sources}:
            # a volume that is not mounted right now has nothing to show
            with contextlib.suppress(OSError):
                listing[directory] = list_directories(directory)
        return source_groups(sources, listing)

    def _groups_from_settings(self) -> list[SnapshotGroup]:
        """Raises OSError."""
        pool = self.config.get("btr_pool_dir")
        snapshots_dir = self.config.get("snapshots_dir")
        # The subvolume to replace is the snapshot prefix, untouched:
        # "@" -> @, "@home" -> @home, "@root" -> @root (never mistaken for "@")
        return [SnapshotGroup(name, os.path.join(pool, name), snapshots_dir, snapshots, label=name)
                for name, snapshots in group_snapshots(list_directories(snapshots_dir))]

    def get_snapshots(self) -> list[SnapshotGroup]:
        """Get available snapshots grouped by subvolume.

        When btrbk cannot tell its configuration (a rescue system without it,
        for instance) the paths in the settings are used, and `notice` says why.
        """
        self.notice = ""
        if self.config.get("use_btrbk_conf"):
            try:
                return self._groups_from_btrbk()
            except BtrbkError as err:
                self.notice = f"btrbk.conf not usable ({err}), using the paths in Settings"
        try:
            return self._groups_from_settings()
        except OSError:
            return []

    def format_snapshot_name(self, snapshot: str) -> str:
        """Format snapshot name for display."""
        if self.config.get("show_timestamps", True):
            parts = split_snapshot_name(snapshot)
            dt = parse_btrbk_timestamp(parts[1]) if parts else None
            if dt:
                return f"{snapshot} ({dt.strftime('%Y-%m-%d %H:%M:%S')})"
        return snapshot

    def restore_snapshot(self, source_path: str, current_subvol: str) -> tuple[str, str]:
        """Replace the subvolume `current_subvol` with a writable snapshot of `source_path`.

        Returns (outcome, reason), outcome being one of:
            "success"         - restore completed and verified
            "failed"          - restore failed but rollback succeeded (previous state restored)
            "rollback_failed" - restore failed AND rollback failed (inconsistent state, .BROKEN kept)
        """
        # Pre-check: the source snapshot must exist before touching the current subvolume
        if not os.path.exists(source_path):
            return "failed", f"{source_path} no longer exists"

        timestamp = datetime.now().strftime("%Y%m%d_%H%M%S")
        broken_subvol = f"{current_subvol}.BROKEN.{timestamp}"
        # Before the move: afterwards / and /home are mounted from the .BROKEN one
        kind = subvolume_kind(read_mountinfo(), os.path.realpath(current_subvol))

        current_existed = os.path.exists(current_subvol)

        if current_existed:
            # Guard: it must be a real btrfs subvolume before moving it
            # (avoids moving a plain directory by mistake)
            reason = run_command(["btrfs", "subvolume", "show", current_subvol])
            if reason:
                return "failed", f"{current_subvol} is not a btrfs subvolume: {reason}"

            # rename(2) would silently replace an empty directory
            if os.path.exists(broken_subvol):
                return "failed", f"{broken_subvol} already exists"

            # Move current to .BROKEN. rename(2) rather than mv: across
            # filesystems it fails instead of starting to copy a subvolume
            try:
                os.rename(current_subvol, broken_subvol)
            except OSError as err:
                return "failed", f"cannot move {current_subvol}: {err}"

        def roll_back(reason: str) -> tuple[str, str]:
            """Put the original subvolume back in place."""
            if current_existed:
                try:
                    os.rename(broken_subvol, current_subvol)
                except OSError as err:
                    return "rollback_failed", f"{reason}; original kept as {broken_subvol} ({err})"
            return "failed", reason

        # Create new snapshot
        reason = run_command(["btrfs", "subvolume", "snapshot", source_path, current_subvol])
        if reason:
            return roll_back(f"snapshot failed: {reason}")

        # Verify restore success
        reason = self.verify_restore_success(current_subvol, kind)
        if reason:
            # Full rollback: remove the failed subvolume and restore the original
            err = run_command(["btrfs", "subvolume", "delete", current_subvol])
            if err:
                # The failed subvolume still holds the path: the original cannot go back
                return "rollback_failed", (f"{reason}; cannot remove the failed restore ({err}), "
                                           f"original kept as {broken_subvol}")
            return roll_back(reason)

        # Auto cleanup if enabled (only if there was an original to remove)
        if self.config.get("auto_cleanup", False) and current_existed:
            run_command(["btrfs", "subvolume", "delete", broken_subvol])

        return "success", ""

    def verify_restore_success(self, restored_subvol: str, kind: str) -> str | None:
        """Verify restored subvolume integrity. Returns None when fine, else the reason.

        `kind` comes from subvolume_kind().
        """
        if not os.path.exists(restored_subvol):
            return "restored subvolume is missing"

        # Verify it's a valid btrfs subvolume
        reason = run_command(["btrfs", "subvolume", "show", restored_subvol])
        if reason:
            return f"restored path is not a subvolume: {reason}"

        try:
            if kind == "root":
                for d in ["etc", "usr", "var", "bin"]:
                    if not os.path.exists(os.path.join(restored_subvol, d)):
                        return f"restored root has no /{d}"
                for f in ["etc/fstab", "etc/passwd"]:
                    if not os.path.isfile(os.path.join(restored_subvol, f)):
                        return f"restored root has no /{f}"
            elif kind == "home":
                if not os.listdir(restored_subvol):
                    return "restored home is empty"
            else:
                # Any other subvolume: just verify readable
                os.listdir(restored_subvol)
        except OSError as err:
            return f"restored subvolume is unreadable: {err}"

        return None

    def _target_from_conf(self) -> BackupTarget:
        """The target for the paths in the settings: the first ssh one in btrbk.conf."""
        try:
            conf = Path(BTRBK_CONF).read_text()
        except OSError as err:
            raise PurgeError(f"cannot read {BTRBK_CONF}: {err}") from err
        target = parse_ssh_target(conf)
        if target is None:
            raise PurgeError(f"no ssh target in {BTRBK_CONF}")

        rsh = ["ssh"]
        if target.port:
            rsh += ["-p", target.port]
        if target.user:
            rsh += ["-l", target.user]
        if target.identity:
            rsh += ["-i", target.identity]
        return BackupTarget(path=target.path, rsh=(*rsh, target.host))

    def get_received_uuids(self, target: BackupTarget) -> set[str]:
        """received_uuid of every subvolume present on a backup target.

        Raises PurgeError when the target is not reachable. The caller must
        then refuse to purge: without knowing what the target holds, there is
        no way to tell which snapshot is still needed as parent for the next
        incremental send.
        """
        if target.type != "send-receive":
            return set()  # raw images: nothing to compare, the subvolume is skipped

        command = ["btrfs", "subvolume", "list", "-u", "-R", target.path]
        if target.rsh:
            command = [target.rsh[0], "-o", "ConnectTimeout=10", "-o", "BatchMode=yes", *target.rsh[1:],
                       f"sudo btrfs subvolume list -u -R {shlex.quote(target.path)}"]
        try:
            result = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True,
                                    text=True, timeout=60)
        except (subprocess.SubprocessError, OSError) as err:
            raise PurgeError(f"backup target {target.path} unreachable: {err}") from err
        if result.returncode != 0:
            raise PurgeError(f"backup target {target.path} unreachable: "
                             f"{last_line(result.stderr) or f'{command[0]} failed'}")

        return parse_received_uuids(result.stdout)

    def get_local_uuid(self, snapshot_path: str) -> str | None:
        """UUID of a local subvolume, or None if it cannot be read."""
        try:
            result = subprocess.run(["btrfs", "subvolume", "show", snapshot_path],
                                    stdin=subprocess.DEVNULL, capture_output=True, text=True)
        except OSError:
            return None
        if result.returncode != 0:
            return None
        return parse_subvolume_uuid(result.stdout)

    def plan_purge(self) -> PurgePlan:
        """Work out which old snapshots can go, keeping the ones the target still needs.

        btrbk does not protect snapshots that serve as parent for incremental
        backups (see btrbk.conf(5)), so deleting the newest snapshot the target
        also holds forces the next run into a full send — for a large subvolume
        that means hours of transfer. We therefore keep the newest snapshot
        present on the target *and* everything after it.

        Raises PurgeError when a target cannot be queried.
        """
        if self.config.get("use_btrbk_conf"):
            try:
                groups = self._groups_from_btrbk()
            except BtrbkError as err:
                raise PurgeError(f"btrbk.conf not usable: {err}") from err
        else:
            target = self._target_from_conf()
            try:
                groups = self._groups_from_settings()
            except OSError as err:
                raise PurgeError(f"cannot read snapshots directory: {err}") from err
            for group in groups:
                group.targets = [target]

        received: dict[BackupTarget, set[str]] = {}
        candidates = []
        for group in groups:
            if len(group.snapshots) <= 1:
                continue
            for target in group.targets:
                if target not in received:
                    received[target] = self.get_received_uuids(target)
            paths = [os.path.join(group.snapshots_dir, name) for name in reversed(group.snapshots)]  # oldest first
            candidates.append((group.label, [(path, self.get_local_uuid(path)) for path in paths],
                               [received[target] for target in group.targets]))
        return compute_purge_plan(candidates)

    def execute_purge(self, plan: PurgePlan) -> tuple[int, int]:
        """Delete the planned snapshots. Returns (deleted, failed)."""
        deleted = sum(run_command(["btrfs", "subvolume", "delete", path]) is None for path in plan.delete)
        return deleted, len(plan.delete) - deleted

    def pool_dirs(self) -> list[str]:
        """Where restores leave their .BROKEN subvolumes: next to what they replace."""
        if self.config.get("use_btrbk_conf"):
            # volumes not mounted right now are left out
            with contextlib.suppress(BtrbkError):
                pools = dict.fromkeys(os.path.dirname(s.subvolume) for s in btrbk_sources())
                return [pool for pool in pools if os.path.isdir(pool)]
        return [self.config.get("btr_pool_dir")]

    def clean_broken_subvolumes(self, pools: list[str]) -> tuple[int, int]:
        """Delete every .BROKEN subvolume in the pools. Returns (deleted, failed); raises OSError."""
        broken = [os.path.join(pool, name) for pool in pools for name in list_directories(pool)
                  if ".BROKEN" in name]
        deleted = sum(run_command(["btrfs", "subvolume", "delete", path]) is None for path in broken)
        return deleted, len(broken) - deleted


# --- user interface -----------------------------------------------------------

def put(stdscr, y: int, x: int, text: str, attr: int = 0):
    """Write `text` at (y, x), clipped at the right edge.

    Off-screen coordinates are ignored: no drawing can raise or wrap, whatever
    the terminal size.
    """
    height, width = stdscr.getmaxyx()
    if y < 0 or x < 0 or y >= height or x >= width:
        return
    # curses raises after writing the bottom-right cell, though the cell is drawn
    with contextlib.suppress(curses.error):
        stdscr.addstr(y, x, text[:width - x], attr)


def put_centered(stdscr, y: int, text: str, attr: int = 0):
    _, width = stdscr.getmaxyx()
    put(stdscr, y, max(0, (width - len(text)) // 2), text, attr)


def put_separator(stdscr, y: int):
    _, width = stdscr.getmaxyx()
    put(stdscr, y, 0, "-" * width)


def key_char(key: int) -> str | None:
    """Lowercase ASCII letter for a key code, if it is one."""
    if 0 <= key < 128 and chr(key).isalpha():
        return chr(key).lower()
    return None


class TUIApp:
    """Main TUI application."""

    def __init__(self, config_file: Path | None = None):
        self.config = Config(config_file)
        self.snapshot_manager = SnapshotManager(self.config)
        self.current_screen = "main"
        self.selected_row = 0
        self.selected_col = 0
        self.status_message = ""
        self.status_until = 0.0
        self.reboot_needed = False  # Track if reboot is needed
        # Snapshot cache: avoids rereading the filesystem on every frame.
        # None = cache invalidated (recomputed on the next access).
        self._snapshot_cache: list[SnapshotGroup] | None = None

    def get_snapshots_cached(self) -> list[SnapshotGroup]:
        """Return the cached snapshots, recomputing them only if invalidated."""
        if self._snapshot_cache is None:
            self._snapshot_cache = self.snapshot_manager.get_snapshots()
        return self._snapshot_cache

    def invalidate_snapshots(self):
        """Invalidate the cache: the next access rereads the filesystem."""
        self._snapshot_cache = None

    def init_colors(self):
        """Initialize color pairs."""
        curses.start_color()
        curses.use_default_colors()

        # Color pairs
        curses.init_pair(1, curses.COLOR_BLACK, curses.COLOR_CYAN)    # Selected item
        curses.init_pair(2, curses.COLOR_RED, -1)                    # Headers
        curses.init_pair(3, curses.COLOR_GREEN, -1)                  # Success
        curses.init_pair(4, curses.COLOR_YELLOW, -1)                 # Warning
        curses.init_pair(5, curses.COLOR_WHITE, curses.COLOR_BLACK)  # Status bar
        curses.init_pair(6, curses.COLOR_CYAN, -1)                   # Info

    def set_status(self, message: str, seconds: float = STATUS_SHORT):
        """Set status message, shown for `seconds`."""
        self.status_message = message
        self.status_until = time.monotonic() + seconds

    def show_busy(self, stdscr, message: str):
        """Show a message right away, before an operation that blocks the interface.

        set_status alone is not enough: the message would only be drawn on the
        next frame, that is once the operation is already over.
        """
        self.set_status(message)
        self.draw_screen(stdscr)
        stdscr.refresh()

    def draw_header(self, stdscr):
        """Draw application header."""
        _, width = stdscr.getmaxyx()
        put(stdscr, 0, 0, f"BTRBK TUI v{VERSION}".center(width), curses.color_pair(5) | curses.A_BOLD)
        put_separator(stdscr, 1)

    def draw_footer(self, stdscr):
        """Draw application footer with key bindings."""
        height, _ = stdscr.getmaxyx()

        if self.current_screen == "main":
            keys = [
                "Up/Down: Navigate", "Left/Right: Switch", "ENTER: Restore",
                "S: Settings", "R: Refresh", "I: Snapshot", "P: Purge OLD", "B: Clean BROKEN",
            ]
            if self.reboot_needed:
                keys.append("H: REBOOT")
            keys.append("Q: Quit")
            footer_text = " | ".join(keys)
        else:
            footer_text = "Up/Down: Navigate | ENTER: Edit | SPACE: Toggle | S: Save | ESC: Back | Q: Quit"

        put_separator(stdscr, height - 2)
        put(stdscr, height - 1, 0, footer_text, curses.color_pair(5))

    def draw_status(self, stdscr):
        """Draw status message if any."""
        height, _ = stdscr.getmaxyx()

        if self.status_message and time.monotonic() < self.status_until:
            put(stdscr, height - 3, 0, self.status_message, curses.color_pair(6))
            return

        self.status_message = ""
        # Show reboot warning only when no temporary messages are active
        if self.reboot_needed:
            put(stdscr, height - 3, 0, "WARNING: REBOOT REQUIRED - Press H to reboot system",
                curses.color_pair(4) | curses.A_BOLD)

    def clamp_selection(self, groups):
        """Bring the selection back within bounds.

        Lists change after refresh, purge and restore, and a selection past
        the end of a list would be invisible.
        """
        self.selected_col = max(0, min(self.selected_col, len(groups) - 1))
        rows = len(groups[self.selected_col].snapshots) if groups else 0
        self.selected_row = max(0, min(self.selected_row, rows - 1))

    def draw_main_screen(self, stdscr):
        """Draw main snapshot selection screen with dynamic columns."""
        height, width = stdscr.getmaxyx()
        groups = self.get_snapshots_cached()

        self.clamp_selection(groups)
        first_col, columns = visible_columns(self.selected_col, len(groups), width)

        # Where the selected column lives: each volume has its own paths
        if groups:
            selected_group = groups[self.selected_col]
            info = f"Pool: {selected_group.pool} | Snapshots: {selected_group.snapshots_dir}"
        elif self.config.get("use_btrbk_conf") and not self.snapshot_manager.notice:
            info = "Volumes from btrbk.conf"
        else:
            info = f"Pool: {self.config.get('btr_pool_dir')} | Snapshots: {self.config.get('snapshots_dir')}"
        if columns < len(groups):
            info = f"[columns {first_col + 1}-{first_col + columns} of {len(groups)}] {info}"
        put(stdscr, 2, 2, info, curses.A_DIM)
        if self.snapshot_manager.notice:
            put(stdscr, 1, 2, f" {self.snapshot_manager.notice} ", curses.color_pair(4))

        if not groups:
            put_centered(stdscr, height // 2, "No snapshots found!", curses.color_pair(4) | curses.A_BOLD)
            put_centered(stdscr, height // 2 + 1, "S: check the paths | I: create snapshots", curses.A_DIM)
            return

        # Calculate column positions dynamically
        col_width = max(1, (width - 4) // columns)
        text_width = max(1, col_width - 2)
        start_y = 4
        # Rows from start_y down to the line above the status bar; the row in
        # between is kept for the "more below" indicator
        visible = max(1, height - 4 - start_y - 1)

        for col_idx, group in enumerate(groups[first_col:first_col + columns], first_col):
            snapshots = group.snapshots
            col_x = 2 + (col_idx - first_col) * col_width
            header = f"{group.name.upper()} ({len(snapshots)})"
            if group.label != group.name:  # several pools: say which one
                header += f" {group.pool}"
            put(stdscr, start_y - 1, col_x, header[:text_width], curses.color_pair(2) | curses.A_BOLD)

            # Only the selected column scrolls, just enough to keep the cursor visible
            first = max(0, self.selected_row + 1 - visible) if col_idx == self.selected_col else 0

            for row in range(first, min(first + visible, len(snapshots))):
                display_name = self.snapshot_manager.format_snapshot_name(snapshots[row])
                selected = col_idx == self.selected_col and row == self.selected_row
                put(stdscr, start_y + row - first, col_x, display_name[:text_width],
                    curses.color_pair(1) if selected else 0)

            if len(snapshots) > visible:
                last = min(first + visible, len(snapshots))
                position = f"[{first + 1}-{last} of {len(snapshots)}]"
                put(stdscr, start_y + visible, col_x, position[:text_width], curses.A_DIM)

    def draw_settings_screen(self, stdscr):
        """Draw settings configuration screen."""
        height, _ = stdscr.getmaxyx()
        start_y = 4

        put(stdscr, start_y - 1, 4, "SETTINGS", curses.color_pair(2) | curses.A_BOLD)

        for i, (label, key) in enumerate(SETTINGS):
            y = start_y + i * 2
            if y >= height - 6:  # Don't write too close to bottom
                break

            value = self.config.get(key)
            value_str = ("Yes" if value else "No") if isinstance(value, bool) else str(value)
            if key in PATH_SETTINGS and self.config.get("use_btrbk_conf"):
                value_str += "  (only if btrbk.conf is not usable)"
            attr = curses.color_pair(1) if i == self.selected_row else 0
            put(stdscr, y, 4, f"{label}:", attr)
            put(stdscr, y + 1, 6, value_str, attr)

        # Show config file path and status
        config_exists = "EXISTS" if self.config.path.exists() else "NOT FOUND"
        put(stdscr, height - 5, 4, f"Config: {self.config.path} ({config_exists})", curses.A_DIM)
        if self.config.read_from:
            put(stdscr, height - 4, 4, f"Read from the old location {self.config.read_from}: saving moves it",
                curses.A_DIM)

    def draw_screen(self, stdscr):
        """Draw the whole interface."""
        # erase() and not clear(): clear() forces a full terminal repaint on
        # every refresh, which means flicker on every frame
        stdscr.erase()
        self.draw_header(stdscr)
        if self.current_screen == "main":
            self.draw_main_screen(stdscr)
        else:
            self.draw_settings_screen(stdscr)
        self.draw_status(stdscr)
        self.draw_footer(stdscr)

    def create_snapshot(self, stdscr) -> str | None:
        """Run `btrbk run --progress`, streaming its output. Returns None on success, else the reason."""
        height, _ = stdscr.getmaxyx()

        stdscr.erase()
        self.draw_header(stdscr)
        put_centered(stdscr, 4, "Creating Snapshots with btrbk...", curses.color_pair(2) | curses.A_BOLD)
        put_centered(stdscr, 6, "Press ESC to cancel or wait for completion", curses.A_DIM)

        # Simple output area - only horizontal borders
        output_start_y = 8
        output_height = max(1, height - 12)
        put_separator(stdscr, output_start_y - 1)
        put_separator(stdscr, output_start_y + output_height)
        stdscr.refresh()

        try:
            # Own session: no controlling terminal, so a stray ssh password
            # prompt fails instead of scribbling over the curses screen, and
            # the whole process tree (btrfs send, ssh, pv) can be signalled at
            # once on cancel.
            process = subprocess.Popen(["btrbk", "run", "--progress"], stdin=subprocess.DEVNULL,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                       start_new_session=True)
        except OSError as err:
            return f"cannot run btrbk: {err}"

        streams = {process.stdout.fileno(): StreamSplitter(), process.stderr.fileno(): StreamSplitter()}
        log = OutputLog()
        cancelled_at = exited_at = None
        killed = False

        stdscr.timeout(50)
        try:
            while True:
                if stdscr.getch() == KEY_ESC and cancelled_at is None:
                    # SIGINT to the whole group is what Ctrl-C does in a shell,
                    # the case btrbk is written for: it aborts and logs the
                    # transaction.
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(process.pid, signal.SIGINT)
                    cancelled_at = time.monotonic()
                    put_centered(stdscr, height - 2, "Cancelling, waiting for btrbk to stop...",
                                 curses.color_pair(4) | curses.A_BOLD)
                    stdscr.refresh()

                if cancelled_at and not killed and time.monotonic() - cancelled_at > 5:
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(process.pid, signal.SIGKILL)
                    killed = True

                dirty = False
                readable = select.select(list(streams), [], [], 0)[0] if streams else []
                for fd in readable:
                    data = os.read(fd, 65536)
                    lines = streams[fd].feed(data) if data else streams.pop(fd).flush()
                    for text, transient in lines:
                        dirty |= log.push(text, transient)
                if dirty:
                    self.render_output_area(stdscr, log.lines, output_start_y, output_height)
                    stdscr.refresh()

                # Leave only once btrbk is gone, so the SIGKILL escalation above
                # stays armed. If something still holds the pipes open after it
                # exited, do not wait for it forever.
                if exited_at is None and process.poll() is not None:
                    exited_at = time.monotonic()
                if exited_at and (not streams or (not dirty and time.monotonic() - exited_at > 0.5)):
                    break
        finally:
            stdscr.timeout(100)
            process.stdout.close()
            process.stderr.close()

        succeeded = process.wait() == 0

        if cancelled_at:
            # btrbk has cleaned up and gone: whatever ignored SIGINT must not
            # outlive the cancel as an orphan running as root
            with contextlib.suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            return "cancelled by user"

        # ASCII only: under pkexec the locale is C and glyphs would be garbled
        if succeeded:
            put_centered(stdscr, height - 2, "[OK] Snapshots created successfully! Press any key to continue...",
                         curses.color_pair(3) | curses.A_BOLD)
        else:
            put_centered(stdscr, height - 2, "[FAILED] Error creating snapshots! Press any key to continue...",
                         curses.color_pair(4) | curses.A_BOLD)
        stdscr.refresh()

        stdscr.timeout(-1)
        stdscr.getch()
        stdscr.timeout(100)

        if succeeded:
            return None
        return log.lines[-1] if log.lines else "btrbk exited with an error"

    def render_output_area(self, stdscr, lines: list[str], start_y: int, height: int):
        """Redraw the output area with the last `height` lines, clearing leftovers first."""
        _, width = stdscr.getmaxyx()
        for row in range(height):
            put(stdscr, start_y + row, 0, " " * width)
        for idx, line in enumerate(lines[-height:]):
            put(stdscr, start_y + idx, 0, line)

    def confirm_dialog(self, stdscr, message: str) -> bool:
        """Show confirmation dialog."""
        if not self.config.get("confirm_actions", True):
            return True

        height, width = stdscr.getmaxyx()
        hint = "Y: Yes | N: No"
        lines = message.splitlines()
        dialog_width = max(8, min(max([*map(len, lines), len(hint)]) + 6, width - 4))
        dialog_height = len(lines) + 4  # border, message, blank, hint, border
        dialog_y = height // 2 - dialog_height // 2
        dialog_x = max(0, (width - dialog_width) // 2)
        inner = dialog_width - 2

        border = f"+{'-' * inner}+"
        put(stdscr, dialog_y, dialog_x, border, curses.A_BOLD)
        for i in range(1, dialog_height - 1):
            put(stdscr, dialog_y + i, dialog_x, f"|{' ' * inner}|", curses.A_BOLD)
        put(stdscr, dialog_y + dialog_height - 1, dialog_x, border, curses.A_BOLD)
        for i, line in enumerate(lines):
            put(stdscr, dialog_y + 1 + i, dialog_x + 3, line[:max(0, inner - 4)])
        put(stdscr, dialog_y + dialog_height - 2, dialog_x + 3, hint[:max(0, inner - 4)])
        stdscr.refresh()

        stdscr.timeout(-1)
        try:
            while True:
                key = stdscr.getch()
                if key_char(key) == "y":
                    return True
                if key == KEY_ESC or key_char(key) == "n":
                    return False
        finally:
            stdscr.timeout(100)

    def edit_setting(self, stdscr, key: str):
        """Edit a configuration setting."""
        current_value = self.config.get(key)

        if isinstance(current_value, bool):
            self.toggle_setting(key)
            return

        height, width = stdscr.getmaxyx()

        # Clear area for input
        for i in range(5):
            put(stdscr, height // 2 - 2 + i, 4, " " * max(0, width - 8))

        input_y = height // 2 + 1
        input_x = 9
        input_width = max(1, width - input_x - 4)
        put(stdscr, height // 2 - 1, 4, f"Edit {key}: ")
        put(stdscr, height // 2, 4, f"Current: {current_value}")
        put(stdscr, input_y, 4, "New: ")
        put(stdscr, height // 2 + 3, 4, "Press ENTER to confirm, ESC to cancel")

        curses.curs_set(1)
        stdscr.timeout(-1)
        text = ""
        try:
            while True:
                # When the text does not fit, show its tail: where the typing happens
                tail = text[-input_width:]
                put(stdscr, input_y, input_x, " " * input_width)
                put(stdscr, input_y, input_x, tail)
                with contextlib.suppress(curses.error):
                    stdscr.move(input_y, input_x + len(tail))
                stdscr.refresh()

                ch = stdscr.getch()
                if ch in ENTER_KEYS:
                    confirmed = True
                    break
                if ch == KEY_ESC:
                    confirmed = False
                    break
                if ch in BACKSPACE_KEYS:
                    text = text[:-1]
                elif 32 <= ch < 127:
                    text += chr(ch)
        finally:
            stdscr.timeout(100)
            curses.curs_set(0)

        new_path = text.strip()
        if not confirmed or not new_path:
            self.set_status("Edit cancelled")
            return

        self.config.set(key, new_path)
        # Whoever types a path wants it used
        updated = f"Updated {key}"
        if self.config.get("use_btrbk_conf"):
            self.config.set("use_btrbk_conf", False)
            updated += ", volumes no longer from btrbk.conf"
        self.invalidate_snapshots()
        if not self.config.save():
            self.set_status(f"{updated} but could NOT save the config file", STATUS_LONG)
        elif os.path.isdir(new_path):
            self.set_status(updated, STATUS_MEDIUM)
        else:
            # Warn if a directory path does not exist
            self.set_status(f"{updated} (WARNING: path does not exist)", STATUS_LONG)

    def toggle_setting(self, key: str):
        """Toggle a boolean setting and save."""
        value = self.config.get(key)
        if not isinstance(value, bool):
            return
        self.config.set(key, not value)
        self.invalidate_snapshots()  # use_btrbk_conf changes what there is to show
        label = next(label for label, name in SETTINGS if name == key)
        state = "No" if value else "Yes"
        if self.config.save():
            self.set_status(f"{label}: {state}", STATUS_MEDIUM)
        else:
            self.set_status(f"{label}: {state} (could NOT save the config file)", STATUS_LONG)

    def handle_main_input(self, stdscr, key):
        """Handle input for main screen with dynamic columns."""
        groups = self.get_snapshots_cached()
        self.clamp_selection(groups)

        if key == curses.KEY_UP:
            self.selected_row -= 1
        elif key == curses.KEY_DOWN:
            self.selected_row += 1
        elif key == curses.KEY_LEFT:
            self.selected_col -= 1
        elif key == curses.KEY_RIGHT:
            self.selected_col += 1
        elif key == curses.KEY_HOME:
            self.selected_row = 0
        elif key == curses.KEY_END:
            self.selected_row = sys.maxsize
        elif key in ENTER_KEYS:
            self.handle_snapshot_selection(stdscr, groups)
            return
        else:
            action = {
                "s": self.open_settings,
                "r": self.handle_refresh,
                "h": self.handle_reboot,
                "p": self.handle_purge,
                "b": self.handle_clean_broken,
                "i": self.handle_create_snapshot,
            }.get(key_char(key))
            if action:
                action(stdscr)
            return
        self.clamp_selection(groups)

    def open_settings(self, _stdscr):
        self.current_screen = "settings"
        self.selected_row = 0

    def handle_refresh(self, _stdscr):
        # Invalidate cache and force re-read from filesystem
        self.invalidate_snapshots()
        self.set_status("Snapshots refreshed")

    def handle_reboot(self, stdscr):
        if not self.reboot_needed:
            self.set_status("No reboot needed")
        elif self.confirm_dialog(stdscr, "Reboot system now?"):
            run_command(["sync"])
            reason = run_command(["reboot"])
            if reason:
                self.set_status(f"Error: reboot failed: {reason}", STATUS_LONG)
        else:
            self.set_status("Reboot cancelled")

    def handle_purge(self, stdscr):
        # querying the target over ssh takes a moment: say so before blocking
        self.show_busy(stdscr, "Checking backup target...")

        try:
            plan = self.snapshot_manager.plan_purge()
        except PurgeError as err:
            self.set_status(f"Nothing purged (chain left intact): {err}", STATUS_RESULT)
            return

        skipped = f" ({', '.join(plan.skipped)} skipped: nothing in common with the backup target)" if plan.skipped else ""

        if not plan.delete:
            self.set_status(f"No old snapshots to purge{skipped}", STATUS_LONG)
            return

        self.draw_screen(stdscr)
        if not self.confirm_dialog(stdscr, f"Delete {len(plan.delete)} old snapshots? The backup chain is kept."):
            self.set_status("Purge cancelled")
            return

        self.show_busy(stdscr, "Purging old snapshots...")
        deleted, failed = self.snapshot_manager.execute_purge(plan)
        self.invalidate_snapshots()
        hooks = self.run_post_change_hooks(stdscr) if deleted else ""

        if failed:
            self.set_status(f"Purged {deleted} old snapshots, {failed} could NOT be deleted{skipped}{hooks}",
                            STATUS_RESULT)
        else:
            self.set_status(f"Purged {deleted} old snapshots{skipped}{hooks}", STATUS_RESULT)

    def handle_clean_broken(self, stdscr):
        pools = self.snapshot_manager.pool_dirs()
        if not self.confirm_dialog(stdscr, "\n".join(["Delete all .BROKEN subvolumes in these places?", *pools])):
            self.set_status("Clean cancelled")
            return

        self.show_busy(stdscr, "Cleaning .BROKEN subvolumes...")
        try:
            deleted, failed = self.snapshot_manager.clean_broken_subvolumes(pools)
        except OSError as err:
            self.set_status(f"Error: cannot read pool directory: {err}", STATUS_LONG)
            return

        if failed:
            self.set_status(f"Cleaned {deleted} .BROKEN subvolumes, {failed} could NOT be deleted (still mounted?)",
                            STATUS_RESULT)
        elif deleted:
            self.set_status(f"Cleaned {deleted} .BROKEN subvolumes", STATUS_RESULT)
        else:
            self.set_status("No .BROKEN subvolumes found", STATUS_MEDIUM)

    def handle_create_snapshot(self, stdscr):
        if not self.confirm_dialog(stdscr, "Create new snapshots with btrbk?"):
            self.set_status("Snapshot creation cancelled")
            return

        reason = self.create_snapshot(stdscr)
        # even an interrupted run may have created snapshots already
        self.invalidate_snapshots()
        hooks = self.run_post_change_hooks(stdscr)
        if reason:
            self.set_status(f"Snapshot creation failed: {reason}{hooks}", STATUS_RESULT)
        else:
            self.set_status(f"Snapshots created successfully{hooks}", STATUS_LONG)

    def run_post_change_hooks(self, stdscr) -> str:
        """Run the post-change hooks. Returns what to add to the status line:
        nothing when they all succeed (or there are none)."""
        hooks = post_change_hooks(POST_CHANGE_DIR)
        if not hooks:
            return ""
        self.show_busy(stdscr, "Running post-change hooks...")
        failures = []
        for hook in hooks:
            reason = run_command([str(hook)])
            if reason:
                failures.append(f"{hook.name}: {reason}")
        return f" (hook failed: {'; '.join(failures)})" if failures else ""

    def handle_snapshot_selection(self, stdscr, groups):
        """Handle snapshot selection and restoration with dynamic columns."""
        if not groups or not groups[self.selected_col].snapshots:
            return

        group = groups[self.selected_col]
        subvol_name, target = group.name, group.subvolume
        snapshot = group.snapshots[self.selected_row]

        blocker = restore_blocker(read_mountinfo(), os.path.realpath(target), os.path.realpath(group.snapshots_dir))
        if blocker:
            self.set_status(f"Cannot restore {subvol_name}: {blocker}", STATUS_RESULT)
            return

        # The dialog names the path that will be touched: with a wrong pool in
        # the settings a new subvolume would be created instead of replaced
        if os.path.exists(target):
            effect = f"Replaces {target} (the old one is kept as .BROKEN)"
        else:
            effect = f"WARNING: {target} does not exist, it will be CREATED"
        if not self.confirm_dialog(stdscr, f"Restore {subvol_name} from {snapshot}?\n{effect}"):
            self.set_status("Restore cancelled")
            return

        self.show_busy(stdscr, f"Restoring {subvol_name}...")

        outcome, reason = self.snapshot_manager.restore_snapshot(
            os.path.join(group.snapshots_dir, snapshot), target)
        if outcome == "success":
            self.reboot_needed = True
            self.set_status(f"{subvol_name} restored! Press H to reboot when ready", STATUS_RESULT)
        elif outcome == "rollback_failed":
            self.set_status(f"CRITICAL: {subvol_name} restore AND rollback failed, manual recovery needed: {reason}",
                            STATUS_CRITICAL)
        else:
            self.set_status(f"Error: {subvol_name} restore failed, rolled back: {reason}", STATUS_RESULT)
        self.invalidate_snapshots()

    def handle_settings_input(self, stdscr, key):
        """Handle input for settings screen."""
        setting = SETTINGS[self.selected_row][1]

        if key == curses.KEY_UP:
            self.selected_row = max(0, self.selected_row - 1)
        elif key == curses.KEY_DOWN:
            self.selected_row = min(len(SETTINGS) - 1, self.selected_row + 1)
        elif key in ENTER_KEYS:
            self.edit_setting(stdscr, setting)
        elif key == ord(' '):  # Space to toggle boolean values
            self.toggle_setting(setting)
        elif key_char(key) == "s":
            # Manual save (though auto-save is already active)
            if self.config.save():
                self.set_status("Configuration saved", STATUS_MEDIUM)
            else:
                self.set_status("Error: failed to save configuration", STATUS_LONG)
        elif key == KEY_ESC:
            self.current_screen = "main"
            self.selected_row = 0

    def run(self, stdscr):
        """Main application loop."""
        curses.curs_set(0)
        stdscr.timeout(100)  # Non-blocking input with timeout

        self.init_colors()

        while True:
            self.draw_screen(stdscr)
            stdscr.refresh()

            # Handle input
            key = stdscr.getch()

            if key == -1:  # Timeout, continue loop
                continue
            if key_char(key) == "q":
                break
            if self.current_screen == "main":
                self.handle_main_input(stdscr, key)
            else:
                self.handle_settings_input(stdscr, key)


def print_purge_plan(config_file: Path | None) -> int:
    """Print what a purge would delete, without deleting anything."""
    try:
        plan = SnapshotManager(Config(config_file)).plan_purge()
    except PurgeError as err:
        print(f"Error: {err}", file=sys.stderr)
        return 1
    if not plan.delete:
        print("Nothing to purge.")
    for path in plan.delete:
        print(f"would delete  {path}")
    for label in plan.skipped:
        print(f"skipped       {label} (no snapshot in common with the backup target)")
    return 0


def main():
    """Main entry point."""
    purge_plan = False
    config_file = None
    args = iter(sys.argv[1:])
    for arg in args:
        if arg == "--purge-plan":
            purge_plan = True
        elif arg in ("--config", "-c"):
            value = next(args, None)
            if value is None:
                print(f"Error: {arg} needs a file (try --help)", file=sys.stderr)
                sys.exit(2)
            config_file = Path(value)
        elif arg in ("--version", "-V"):
            print(f"btrbk_tui_pro {VERSION}")
            return
        elif arg in ("--help", "-h"):
            print(f"btrbk_tui_pro {VERSION} - restore Btrfs snapshots created with btrbk\n")
            print("Usage: sudo ./btrbk_tui_pro.py [OPTION]...\n")
            print("  -c, --config FILE  use FILE as configuration (default: ~/.config/btrbk_tui/config.json")
            print("                     of the user who ran sudo)")
            print("  --purge-plan       show what Purge OLD would delete, then exit")
            print("  -V, --version      show the version")
            print("  -h, --help         show this help")
            return
        else:
            print(f"Error: unknown option '{arg}' (try --help)", file=sys.stderr)
            sys.exit(2)

    if os.geteuid() != 0:
        print("Error: This tool requires root privileges.")
        print("Please run with sudo.")
        sys.exit(1)

    if purge_plan:
        sys.exit(print_purge_plan(config_file))

    # Without this curses cannot draw non-ASCII snapshot names
    with contextlib.suppress(locale.Error):
        locale.setlocale(locale.LC_ALL, "")
    # Without this ESC is only recognised after a full second
    os.environ.setdefault("ESCDELAY", "25")

    try:
        app = TUIApp(config_file)
        curses.wrapper(app.run)
    except KeyboardInterrupt:
        print("\nOperation cancelled by user.")
    except Exception as e:
        print(f"Error: {e}")
        sys.exit(1)

if __name__ == "__main__":
    main()

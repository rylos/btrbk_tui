#!/usr/bin/python
import os
import subprocess
import sys
from datetime import datetime

# Configuration, volumes, snapshot naming and restore checks are shared with
# the TUI, so that the three versions agree on all of them
from btrbk_tui_pro import (
    VERSION,
    Config,
    SnapshotManager,
    parse_btrbk_timestamp,
    read_mountinfo,
    restore_blocker,
    split_snapshot_name,
    subvolume_kind,
)


def format_snapshot_name(snapshot):
    """Format snapshot name with timestamp (optional)."""
    parts = split_snapshot_name(snapshot)
    dt = parse_btrbk_timestamp(parts[1]) if parts else None
    return f"{snapshot} ({dt.strftime('%Y-%m-%d %H:%M:%S')})" if dt else snapshot

def display_snapshots(snapshot_groups):
    """Display snapshots organized by groups."""
    if not snapshot_groups:
        print("No snapshots found!")
        sys.exit(1)

    print("Available snapshots:\n")
    print("0. Exit")

    snapshot_list = []
    counter = 1

    for group in snapshot_groups:
        # several pools: say which one
        where = f" in {group.pool}" if group.label != group.name else ""
        print(f"\n--- {group.name.upper()} ({len(group.snapshots)} snapshots){where} ---")

        for snapshot in group.snapshots:
            formatted_name = format_snapshot_name(snapshot)
            print(f"{counter}. {formatted_name}")
            snapshot_list.append((snapshot, group))
            counter += 1

    return snapshot_list

def restore_snapshot(manager, selected_snapshot, group):
    """Restore the selected snapshot with verification and rollback."""
    source_path = os.path.join(group.snapshots_dir, selected_snapshot)
    target_path = group.subvolume
    # Generate unique .BROKEN name with timestamp
    timestamp = datetime.now().strftime("%Y%m%d_%H%M%S")
    broken_path = f"{target_path}.BROKEN.{timestamp}"

    print(f"\nRestoring snapshot: {selected_snapshot}")
    print(f"Type: {group.name}")
    print(f"From: {source_path}")
    print(f"To: {target_path}")

    # Pre-check: the source snapshot must exist
    if not os.path.exists(source_path):
        print(f"❌ Error: source snapshot not found: {source_path}")
        sys.exit(1)

    mountinfo = read_mountinfo()
    blocker = restore_blocker(mountinfo, os.path.realpath(target_path), os.path.realpath(group.snapshots_dir))
    if blocker:
        print(f"❌ Error: {blocker}. Operation cancelled.")
        sys.exit(1)
    # Before the move: afterwards / and /home are mounted from the .BROKEN one
    kind = subvolume_kind(mountinfo, os.path.realpath(target_path))

    current_existed = os.path.exists(target_path)

    # Guard: the current subvolume must be a real btrfs subvolume
    if current_existed:
        if subprocess.run(["btrfs", "subvolume", "show", target_path],
                          capture_output=True).returncode != 0:
            print(f"❌ Error: {target_path} is not a valid btrfs subvolume. Operation cancelled.")
            sys.exit(1)

        print(f"Moving {target_path} -> {broken_path}")
        if subprocess.run(["mv", "--verbose", target_path, broken_path]).returncode != 0:
            print("❌ Error: cannot move the current subvolume. Operation cancelled.")
            sys.exit(1)

    # Create snapshot
    print("Creating snapshot...")
    if subprocess.run(["btrfs", "subvolume", "snapshot", source_path, target_path]).returncode != 0:
        print("❌ Error: snapshot creation failed. Rolling back...")
        if current_existed:
            if subprocess.run(["mv", broken_path, target_path]).returncode != 0:
                print(f"🔥 CRITICAL: rollback failed! Inconsistent state. Manual recovery: {broken_path}")
                sys.exit(1)
            print("↩️  Rollback complete: previous state restored.")
        sys.exit(1)

    # Verify restore success
    reason = manager.verify_restore_success(target_path, kind)
    if reason:
        print(f"❌ Error: integrity check failed: {reason}. Rolling back...")
        if subprocess.run(["btrfs", "subvolume", "delete", target_path]).returncode != 0:
            print(f"🔥 CRITICAL: cannot remove the failed subvolume! Manual recovery: {broken_path}")
            sys.exit(1)
        if current_existed:
            if subprocess.run(["mv", broken_path, target_path]).returncode != 0:
                print(f"🔥 CRITICAL: rollback failed! Inconsistent state. Manual recovery: {broken_path}")
                sys.exit(1)
            print("↩️  Rollback complete: previous state restored.")
        sys.exit(1)

    print("✅ Snapshot restored successfully!")

    # Ask about removing .BROKEN
    if current_existed and os.path.exists(broken_path):
        do_remove_broken = input(f"\nDelete the {group.name}.BROKEN snapshot? (y/n): ")
        if do_remove_broken.lower() == 'y':
            print(f"Deleting {broken_path}...")
            if subprocess.run(["btrfs", "subvolume", "delete", broken_path]).returncode == 0:
                print("✅ .BROKEN snapshot deleted!")
            else:
                print("⚠️  Could not delete the .BROKEN snapshot.")

    # Ask about reboot
    do_reboot = input("\nReboot the system? (y/n): ")
    if do_reboot.lower() == 'y':
        print("Rebooting the system...")
        subprocess.run(["sync"])
        subprocess.run(["reboot"])

def main():
    """Main function."""
    # btrfs operations need root privileges
    if os.geteuid() != 0:
        print("❌ Error: this tool needs root privileges. Run it with sudo.")
        sys.exit(1)

    print(f"🔄 BTRBK TUI v{VERSION} - Dynamic CLI Version")
    print("=" * 50)

    # Same configuration and same volumes as the TUI versions
    manager = SnapshotManager(Config())
    snapshot_groups = manager.get_snapshots()
    if manager.notice:
        print(f"⚠️  {manager.notice}")

    # Display snapshots
    snapshot_list = display_snapshots(snapshot_groups)

    # Get user choice
    try:
        choice = int(input(f"\nChoose the snapshot to restore (0-{len(snapshot_list)}): "))
    except ValueError:
        print("❌ Invalid choice. Enter a number.")
        sys.exit(1)

    # Exit if 0
    if choice == 0:
        print("👋 Exiting...")
        sys.exit(0)

    # Validate choice
    if 1 <= choice <= len(snapshot_list):
        selected_snapshot, group = snapshot_list[choice - 1]
        restore_snapshot(manager, selected_snapshot, group)
    else:
        print("❌ Invalid choice.")
        sys.exit(1)

if __name__ == "__main__":
    main()


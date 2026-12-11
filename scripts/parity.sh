#!/usr/bin/env bash
# The workflow parity suite, v0 (docs/plan.md, Testing strategy): the
# workflows people cite for staying on X11, each run through the bridges,
# and a table of what passes, what fails, and the gaps nothing can do yet.
# Meant to run nightly on a dedicated runner; here it runs in a few minutes.
#
#     scripts/parity.sh            # builds what it needs, runs, prints the table
#
# Exits non-zero if a workflow that worked fails (a gap isn't a failure).
set -uo pipefail
cd "$(dirname "$0")/.."

cargo build --locked -q -p pw-bridge-wayland -p pw-viewer-linux -p pw-hostctl -p pw-hostrun -p pw-host -p pw-prompt -p pw-mcp -p pw-status-relay || exit 1

# Workflow | test binary | test name ("-" for a gap) | what's missing, for gaps
workflows=(
    "xdotool-style scripts|parity|an_xdotool_style_script_types_into_a_bridged_app|"
    "xdotool and wmctrl as an app|parity|an_automation_app_finds_and_types_into_a_bridged_app|"
    "force-quit|parity|force_quit_ends_a_bridged_app_at_once|"
    "colour pick, screenshots|parity|colour_pick_and_screenshots_read_a_bridged_apps_pixels|"
    "screen readers (bridged app)|parity|a_screen_reader_reads_a_bridged_apps_tree|"
    "assistive technology as an app|parity|an_assistive_app_reads_a_bridged_apps_tree|"
    "agents drive apps (MCP)|parity|an_agent_drives_a_bridged_app_through_mcp|"
    "multi-window apps (popups, dialogs)|coexisting|popups_and_dialogs_are_windows_of_their_parent|"
    "multi-window apps on the desktop|coexisting|the_viewer_shows_them_as_the_desktops_own_popups_and_dialogs|"
    "X11 apps as windows|coexisting|x11_apps_get_windows_of_their_own|"
    "X11 desktops in rootful mode|coexisting|a_whole_x11_screen_is_one_window_through_rootful_xwayland|"
    "clipboard both ways|coexisting|the_clipboard_crosses_the_viewer_onto_the_desktop_both_ways|"
    "app sound and microphone|coexisting|legacy_apps_record_the_driving_viewers_microphone|"
    "one-command SSH remote|remote|hostrun_over_ssh_attaches_to_the_other_machines_app|"
    "keyboard grab (desktop mode)|coexisting|desktop_mode_shows_the_session_as_one_tiled_desktop|"
    "permission prompts|prompt|the_prompt_shows_requests_and_its_answer_reaches_the_app|"
    "global hotkeys (native apps, in the session)|stack|a_global_shortcut_reaches_its_app_from_another_apps_window|"
    "global hotkeys (bridged apps, in the session)|parity|a_bridged_app_binds_a_global_shortcut_through_the_portal|"
    "global hotkeys (outside the session)|-|-|the viewer doesn't register the session's shortcuts on its own desktop, so they work only while a session window has the keys"
    "screen sharing (native apps, a window)|prompt|the_prompt_picks_the_window_a_capture_gets|"
    "screen sharing (bridged apps: Zoom, Slack, OBS)|parity|a_bridged_app_shares_a_window_through_the_screencast_portal|"
    "screen sharing and screenshots (apps outside the session)|portal|apps_outside_the_host_share_its_windows_or_the_desktops_through_the_desktops_portal|"
    "notifications (native apps)|coexisting|an_apps_notification_shows_on_the_desktop_and_a_click_reaches_it|"
    "notifications (bridged apps)|coexisting|a_bridged_apps_notification_reaches_the_device_and_a_click_comes_back|"
    "window status (native apps)|coexisting|a_window_waiting_on_the_user_is_told_on_the_desktop|"
    "window status (bridged terminals)|coexisting|a_program_in_a_bridged_terminal_asks_and_the_desktop_is_told|"
    "pointer lock in games|coexisting|an_apps_pointer_lock_reaches_the_desktop_and_relative_motion_comes_back|"
    "keyboard grab in VM clients|coexisting|an_apps_keyboard_grab_reaches_the_desktop|"
)

results=()
failed=0
for w in "${workflows[@]}"; do
    IFS='|' read -r name bin test missing <<<"$w"
    if [ "$bin" = "-" ]; then
        results+=("$name|gap|$missing")
        continue
    fi
    out=$(cargo test --locked -q -p pw-testkit --test "$bin" "$test" -- --exact 2>&1)
    if echo "$out" | grep -q "test result: ok. 1 passed"; then
        if echo "$out" | grep -q "skipped"; then
            results+=("$name|skipped|$(echo "$out" | grep -m1 skipped | sed 's/^[a-z]*: //')")
        else
            results+=("$name|pass|$bin::$test")
        fi
    else
        results+=("$name|FAIL|$bin::$test")
        failed=1
        echo "$out" | tail -30 >&2
    fi
done

printf '\n%-38s %-8s %s\n' "Workflow" "Status" "Checked by / missing"
printf '%-38s %-8s %s\n' "--------" "------" "--------------------"
for r in "${results[@]}"; do
    IFS='|' read -r name status detail <<<"$r"
    printf '%-38s %-8s %s\n' "$name" "$status" "$detail"
done
exit $failed

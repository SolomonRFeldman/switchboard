// The integration tests, one binary: each file a module, so cargo links one
// test binary rather than one per file. Run one file's tests with
// `cargo test --test it <name>::`. The tests that change the process's
// environment (tests/day.rs, tests/integrations.rs, tests/update.rs) are
// binaries of their own, since `set_var` here would race every other test.
// Their stand-ins and panes are Unix's programs, so on Windows, where
// tests/windows.rs tests a server of its own, only what reads the sources
// runs.

#[path = "../common/mod.rs"]
#[cfg(unix)]
mod common;

#[cfg(unix)]
mod agent;
#[cfg(unix)]
mod apply_actions;
#[cfg(unix)]
mod autopilot;
#[cfg(unix)]
mod awake;
#[cfg(unix)]
mod batch_tabs;
#[cfg(unix)]
mod behavior_map;
#[cfg(feature = "browser")]
#[cfg(unix)]
mod browser;
#[cfg(unix)]
mod by_hand;
#[cfg(unix)]
mod claude_here;
#[cfg(unix)]
mod claude_reply;
mod claude_rules;
#[cfg(unix)]
mod codex_review;
#[cfg(feature = "coordinator")]
#[cfg(unix)]
mod coordinator;
#[cfg(unix)]
mod demo;
#[cfg(unix)]
mod design_docs;
#[cfg(unix)]
mod diff;
#[cfg(unix)]
mod files;
#[cfg(unix)]
mod graphics;
#[cfg(unix)]
mod guard_hooks;
#[cfg(unix)]
mod header;
#[cfg(unix)]
mod headless;
#[cfg(unix)]
mod health;
#[cfg(unix)]
mod land_lock;
#[cfg(unix)]
mod lazygit_beside;
#[cfg(unix)]
mod leak_check;
mod links;
#[cfg(unix)]
mod mission;
#[cfg(unix)]
mod mission_links;
#[cfg(unix)]
mod mission_nav;
#[cfg(unix)]
mod mux;
#[cfg(unix)]
mod notes_workspace;
#[cfg(unix)]
mod notify;
#[cfg(unix)]
mod nvim;
mod one_copy;
#[cfg(unix)]
mod persist;
#[cfg(feature = "phone")]
#[cfg(unix)]
mod phone;
#[cfg(unix)]
mod pr_risk;
#[cfg(feature = "routines")]
#[cfg(unix)]
mod routines;
#[cfg(unix)]
mod setup;
#[cfg(unix)]
mod sidebar;
#[cfg(unix)]
mod skill_path;
#[cfg(unix)]
mod slack_send;
#[cfg(unix)]
mod slots;
#[cfg(unix)]
mod sources;
#[cfg(unix)]
mod stand_ins;
#[cfg(unix)]
mod tab_beside;
#[cfg(unix)]
mod tab_digits;
#[cfg(unix)]
mod tab_numbers;
#[cfg(unix)]
mod tab_prs;
#[cfg(unix)]
mod tab_waits;
#[cfg(unix)]
mod tabs;
#[cfg(unix)]
mod try_;
#[cfg(unix)]
mod ui;
#[cfg(unix)]
mod update_main;
#[cfg(unix)]
mod upgrade;
#[cfg(unix)]
mod usage;
#[cfg(unix)]
mod view_again;
#[cfg(unix)]
mod view_beside;
#[cfg(unix)]
mod views;
#[cfg(unix)]
mod wait_ci;
#[cfg(unix)]
mod wait_deploy;
#[cfg(unix)]
mod walkthrough;
#[cfg(unix)]
mod watch_note;
#[cfg(unix)]
mod work_keys;
#[cfg(unix)]
mod worktree_sweep;
#[cfg(unix)]
mod worktrees;
#[cfg(unix)]
mod wt_jump;
#[cfg(unix)]
mod wt_revive;

mod cancel;
mod client;
mod config;
mod control;
mod icons;
mod notify;
mod palette;
mod review;
mod state;
mod strata;
#[cfg(test)]
mod test_support;
mod tray;
mod troubleshoot;
mod ui;
mod updater;

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;

/// Defined in the shared library because the review dialog renders these too.
pub use nixos_update_manager::ApplyMode;

/// Requests handled by the worker loop. The tray menu, the Strata tile, the
/// notification action threads, the review dialog's reader thread, Strata's
/// palette commands and the control interface (`Check` and `Build` only) only
/// ever send these; all real
/// work happens on the main thread, so a check, a build and an apply can never
/// overlap.
///
/// Every variant is `Copy`, and must stay that way: `tray.rs`'s menu closures
/// are `Box<dyn Fn(&mut T)>`, not `FnOnce`, so a payload that cannot be copied
/// out of the closure will not compile.
///
/// Cancelling a build is deliberately not here: it would queue behind the
/// build it is meant to stop. See `cancel.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Check,
    /// Download and build the pending update.
    Build,
    Apply(ApplyMode),
    /// Open the review window on the pending update.
    ReviewChanges,
    /// Write a report about the last failure and open it.
    Troubleshoot(troubleshoot::Action),
    Quit,
}

fn main() -> Result<()> {
    let args = config::Args::parse();
    // A subcommand is a client of the running daemon, not a daemon.
    if let Some(request) = args.request.clone() {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
        std::process::exit(client::run(request));
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cfg = args.resolve()?;
    log::info!(
        "flake={} host={} user={} branch={} cache={}",
        cfg.flake.display(),
        cfg.host,
        cfg.user,
        cfg.branch,
        cfg.cache_dir.display()
    );
    std::fs::create_dir_all(&cfg.cache_dir)?;

    let (tx, rx) = mpsc::channel::<Command>();

    let icons = Arc::new(icons::Icons::load(cfg.icon_dir.as_deref()));

    // With no terminal to open them in, the troubleshooting entries would be
    // dead weight, so the tray leaves them out entirely.
    let troubleshoot_available = cfg.terminal.is_some();
    if !troubleshoot_available {
        log::warn!(
            "no terminal configured; the tray's troubleshooting entries are disabled{}",
            if cfg.frontend.is_strata() {
                " and the tile has no failure report row"
            } else {
                ""
            }
        );
    }

    // Same reasoning as the troubleshooting entries: with no dialog to open,
    // a Review entry would be dead weight, so the tray leaves it out.
    let review_dialog = cfg.review_dialog.clone();
    if review_dialog.is_none() {
        log::warn!("no review dialog found; the review entry is disabled");
    }

    let canceller = cancel::Canceller::default();

    // The tray item, now or -- on Strata -- whenever the tile cannot stand in
    // for it. Each call starts a fresh StatusNotifierItem.
    let start_tray = {
        let tx = tx.clone();
        let icons = icons.clone();
        let canceller = canceller.clone();
        let review_available = review_dialog.is_some();
        move || {
            let service = ksni::TrayService::new(tray::UpdateTray::new(
                tx.clone(),
                icons.clone(),
                canceller.clone(),
                troubleshoot_available,
                review_available,
            ));
            let handle = service.handle();
            service.spawn();
            handle
        }
    };
    // The control interface (#16), on the bus name both frontends own: from
    // the tile's own connection on Strata, from one of its own on the tray.
    let (control_ui, control) = control::new(tx.clone());
    // Strata's palette commands (#42), on the same connection as the control
    // interface, on both frontends: with no Strata running they send nothing.
    let palette_view = strata::View {
        // On the tray frontend Claude opens in the terminal too, so without
        // one it is not offered, as in the tray menu.
        claude_available: cfg.frontend.is_strata() || troubleshoot_available,
        ..strata::View::new(troubleshoot_available, review_dialog.is_some())
    };
    let (palette_ui, palette) = palette::new(tx.clone(), canceller.clone(), palette_view);
    let frontend: Box<dyn ui::Ui> = if cfg.frontend.is_strata() {
        log::info!(
            "frontend: Strata tile {}/{}",
            strata::APP_ID,
            strata::TILE_ID
        );
        Box::new(strata::spawn(
            tx.clone(),
            canceller.clone(),
            strata::View::new(troubleshoot_available, review_dialog.is_some()),
            Box::new(start_tray),
            control,
            palette,
        ))
    } else {
        control::spawn(control, palette);
        Box::new(start_tray())
    };
    let frontend = Box::new(ui::Fanout(vec![
        frontend,
        Box::new(control_ui),
        Box::new(palette_ui),
    ]));

    let notifier = notify::Notifier::new(tx.clone(), icons, cfg.frontend.is_strata());
    let reviewer = review_dialog.map(|dialog| review::Reviewer::new(tx, dialog));
    let mut worker = updater::Worker::new(cfg, Box::new(notifier), frontend, reviewer, canceller);
    worker.restore();

    // The timeout is the worker's own schedule: the periodic check, if one is
    // configured, and the re-poll of a refused apply. Everything else is
    // driven by commands.
    loop {
        match rx.recv_timeout(worker.next_wakeup()) {
            Ok(Command::Check) => worker.check(updater::Trigger::Manual),
            Ok(Command::Build) => worker.build(updater::Trigger::Manual),
            Ok(Command::Apply(mode)) => worker.apply(mode),
            Ok(Command::ReviewChanges) => worker.review(),
            Ok(Command::Troubleshoot(action)) => worker.troubleshoot(action),
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => worker.tick(),
        }
    }

    worker.shutdown();
    Ok(())
}

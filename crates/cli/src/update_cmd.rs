//! `jankykvm update`: the only command that uses the network, and only when run.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use crate::Res;
use jankykvm_update::{self as update, Check};

pub(crate) fn run(config: Option<PathBuf>, check_only: bool, yes: bool) -> Res {
    let me = update::current();
    println!("this version: {me}");
    let installed = crate::service::installed_version();
    if let Some(i) = &installed {
        println!(
            "installed (what starts at login): {}",
            i.as_ref().map_or_else(|e| e.clone(), |v| v.to_string())
        );
    }
    println!("asking GitHub for newer releases…");
    let v = match update::check()? {
        Check::Available(v) => v,
        Check::Unsigned(v) => {
            println!(
                "{v} is published but not signed yet, so it can't be installed automatically. Try again later ({}).",
                update::page(v)
            );
            return Ok(());
        }
        Check::UpToDate => {
            println!("{me} is the latest.");
            if let Some(Ok(i)) = installed
                && i < me
            {
                println!(
                    "But the installed copy is still {i}. Run `service install` with this binary to update it."
                );
            }
            return Ok(());
        }
    };
    println!("{v} is available: {}", update::page(v));
    if check_only {
        return Ok(());
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err("not a terminal, so I can't ask; use --yes to install".into());
        }
        print!("Install {v} now? The tray and daemon restart. [y/N] ");
        std::io::stdout().flush()?;
        let mut a = String::new();
        std::io::stdin().read_line(&mut a)?;
        if !matches!(a.trim(), "y" | "Y" | "yes") {
            println!("nothing changed.");
            return Ok(());
        }
    }
    let config = config.map(std::path::absolute).transpose()?;
    println!("downloading and checking the signature…");
    let staged = update::prepare(v, config.as_deref())?;
    println!("signature OK.");
    staged.install(config.as_deref())?;
    println!("updated to {v}.");
    Ok(())
}

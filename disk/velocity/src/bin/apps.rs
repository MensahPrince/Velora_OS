//! `apps`: find, install, run and remove programs from elsewhere (see apps.md).
//! Under any other name it's that program, which it runs in its own place.

use std::process::ExitCode;

use velocity::apps;

const HELP: &str = "\
Apps from Alpine Linux.

  apps search WORD       what there is
  apps install NAME...   get it, and what it needs
  apps remove NAME...    take it away again
  apps update            bring them all up to date
  apps list              what you've installed

An app is started by its name, or from the desktop's menu.";

fn main() -> ExitCode {
    let mut words = std::env::args();
    let name = words.next().unwrap_or_default();
    let name = name.rsplit('/').next().unwrap_or_default().to_string();
    let words: Vec<String> = words.collect();
    if name != "apps" {
        return run(&name, &words);
    }
    let result = match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["run", program, ..] => return run(program, &words[2..]),
        ["search", wanted @ ..] if !wanted.is_empty() => with_alpine(&[&["search", "--description", "--"], wanted].concat(), false),
        ["install", wanted @ ..] if !wanted.is_empty() => with_alpine(&[&["add", "--"], wanted].concat(), true),
        ["remove", wanted @ ..] if !wanted.is_empty() => with_alpine(&[&["del", "--"], wanted].concat(), true),
        ["update"] => with_alpine(&["--update-cache", "upgrade"], true),
        ["list"] => list(),
        _ => {
            println!("{HELP}");
            return if words.is_empty() || words[0] == "help" { ExitCode::SUCCESS } else { ExitCode::from(2) };
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE, // it has said why
        Err(error) => {
            eprintln!("apps: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(name: &str, words: &[String]) -> ExitCode {
    eprintln!("{name}: {}", apps::run(name, words));
    ExitCode::from(127)
}

/// Whether it went well.
fn with_alpine(words: &[&str], changes: bool) -> std::io::Result<bool> {
    if !apps::is_set_up() {
        println!("The first time, a small part of Alpine Linux is needed: getting it.");
        apps::set_up()?;
    }
    let done = apps::apk(words)?.success();
    if changes {
        // Also after trouble: some of it may have been done.
        apps::link_commands()?;
    }
    Ok(done)
}

fn list() -> std::io::Result<bool> {
    let wanted = std::fs::read_to_string(format!("{}/etc/apk/world", apps::ALPINE)).unwrap_or_default();
    let mut wanted = wanted.lines().filter(|name| !apps::BASE.contains(name)).peekable();
    if wanted.peek().is_none() {
        println!("Nothing yet: `apps search` finds some, `apps install` gets them.");
    }
    wanted.for_each(|name| println!("{name}"));
    Ok(true)
}

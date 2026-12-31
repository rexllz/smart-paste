//! One program for getting a screenshot into a terminal program.
//!
//! `smart-paste` pastes with one key, whatever the clipboard holds (`paste.rs`).
//! `smart-paste shot` takes the screenshot: an area, a long scrolling picture, and a small
//! picture of every new screenshot in the corner of the screen (`shot.rs`).
mod paste;
mod shot;

use std::{env, error::Error, process};

type Res<T> = Result<T, Box<dyn Error>>;

fn main() {
    let mut args = env::args().skip(1).peekable();
    // Only the exact word starts the screenshot; anything else is for pasting, which
    // refuses what it does not know before it sends a key.
    let result = if args.next_if(|arg| arg == "shot").is_some() {
        shot::run(args)
    } else {
        paste::run(args.collect())
    };
    if let Err(e) = result {
        eprintln!("smart-paste: {e}");
        process::exit(1);
    }
}

//! `orc`: sessions for agents and shells that keep running in the background, on macOS and Linux, and in sandboxed
//! agents' machines.

mod agents;
mod attach;
mod config;
mod crypto;
mod devices;
mod enroll;
mod error;
mod exec;
mod frames;
mod herdr;
mod hosts;
mod input;
mod misc;
mod pairing;
mod paths;
mod picker;
mod rex;
mod runtime;
mod sessions;
mod status;
mod term;
mod url;
mod util;
mod ws;
mod commands;

use error::{OrcError, Result};
use serde_json::Value;

/// The words after a command, with its `--flag` and `--name VALUE` options taken out as they are read.
pub struct Args {
    pub words: Vec<String>,
}

impl Args {
    pub fn flag(&mut self, name: &str) -> bool {
        match self.words.iter().position(|w| w == name) {
            Some(index) => {
                self.words.remove(index);
                true
            }
            None => false,
        }
    }

    pub fn value(&mut self, name: &str) -> Result<Option<String>> {
        let Some(index) = self.words.iter().position(|w| w == name) else { return Ok(None) };
        if index + 1 >= self.words.len() || self.words[index + 1].starts_with("--") {
            return Err(OrcError::new(format!("Missing value after {name}.")));
        }
        self.words.remove(index);
        Ok(Some(self.words.remove(index)))
    }

    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn first(&self) -> Option<&str> {
        self.words.first().map(String::as_str)
    }

    /// Whether there is exactly one word and it is not an option.
    pub fn one(&self) -> bool {
        self.words.len() == 1 && !self.words[0].starts_with("--")
    }
}

pub fn emit(value: &Value) {
    println!("{}", serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into()));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Words after `--` are another command's, as in `orc exec`.
    let json = args.iter().take_while(|word| *word != "--").any(|word| word == "--json");
    let code = match commands::run(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("orc: {}", error.message);
            if json {
                emit(&serde_json::json!({ "error": { "code": error.code.as_deref().unwrap_or("failed"), "message": error.message } }));
            }
            1
        }
    };
    std::process::exit(code);
}

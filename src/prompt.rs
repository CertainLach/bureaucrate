use anyhow::Result;
use inquire::Select;
use semver::Version;

use crate::bump::Bump;

pub fn bump(message: &str, levels: &[Bump], current: Bump, from: Option<&Version>) -> Result<Bump> {
    let options: Vec<String> = levels
        .iter()
        .map(|b| match from {
            Some(from) => format!("{b} ({})", b.apply(from)),
            None => b.to_string(),
        })
        .collect();
    let start = levels.iter().position(|b| *b >= current).unwrap_or(0);
    Ok(Select::new(message, options)
        .with_starting_cursor(start)
        .raw_prompt_skippable()?
        .map_or(current, |o| levels[o.index]))
}

pub fn pick(message: &str, options: Vec<String>) -> Result<usize> {
    Ok(Select::new(message, options).raw_prompt()?.index)
}

//! Application-supplied choices, with stable IDs separate from display labels.

use std::collections::HashSet;

use zbus::fdo;

pub(super) type WireChoice = (String, String, Vec<(String, String)>, String);

pub(super) struct Choice {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) options: Vec<(String, String)>,
    pub(super) initial: usize,
}

impl Choice {
    pub(super) fn value(&self, index: usize) -> Option<&str> {
        if self.options.is_empty() {
            ["false", "true"].get(index).copied()
        } else {
            self.options.get(index).map(|(id, _)| id.as_str())
        }
    }
}

pub(super) fn parse(choices: Vec<WireChoice>) -> fdo::Result<Vec<Choice>> {
    let invalid = || fdo::Error::InvalidArgs("Invalid additional choices".into());
    if choices.len() > 32 {
        return Err(invalid());
    }
    let mut ids = HashSet::new();
    let mut bytes = 0usize;
    let mut text = |value: &str| {
        bytes += value.len();
        !value.is_empty() && value.len() <= 1024 && bytes <= 65536
    };
    choices
        .into_iter()
        .map(|(id, label, options, selected)| {
            if !text(&id) || !text(&label) || !ids.insert(id.clone()) || options.len() > 128 {
                return Err(invalid());
            }
            let mut option_ids = HashSet::new();
            for (value, label) in &options {
                if !text(value) || !text(label) || !option_ids.insert(value) {
                    return Err(invalid());
                }
            }
            let mut choice = Choice {
                id,
                label,
                options,
                initial: 0,
            };
            choice.initial = if selected.is_empty() {
                0
            } else if choice.options.is_empty() {
                match selected.as_str() {
                    "false" => 0,
                    "true" => 1,
                    _ => return Err(invalid()),
                }
            } else {
                choice
                    .options
                    .iter()
                    .position(|(id, _)| *id == selected)
                    .ok_or_else(invalid)?
            };
            Ok(choice)
        })
        .collect()
}

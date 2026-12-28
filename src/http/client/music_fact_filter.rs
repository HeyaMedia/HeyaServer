//! The ID and role of a music fact that can open a list of library titles.
use super::{ApiError, invalid, music_people};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Filter {
    pub(super) kind: Option<&'static str>,
    pub(super) id: Option<Uuid>,
    pub(super) role: Option<String>,
}

impl Filter {
    pub(super) fn parse(text: &str) -> Result<Self, ApiError> {
        let (kind, key) = text.split_once(':').ok_or_else(invalid)?;
        let parse = |id: &str| Uuid::try_parse(id).map_err(|_| invalid());
        let (kind, id, role) = match kind {
            "label" => ("label", Some(parse(key)?), None),
            "place" => ("place", Some(parse(key)?), None),
            "person" => {
                let (id, role) = key.split_once(':').ok_or_else(invalid)?;
                music_people::role(role)?;
                ("person", Some(parse(id)?), Some(role.to_owned()))
            }
            "covers" if key == "owned" => ("covers_owned", None, None),
            _ => return Err(invalid()),
        };
        Ok(Self {
            kind: Some(kind),
            id,
            role,
        })
    }
}

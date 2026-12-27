//! What FFmpeg and the tags say about a media file. Programs of background work
//! run at low priority and wait for their turn.
use std::{future::Future, time::Duration};

use anyhow::Result;
use heya_media::probe::{self, SHORT, Tools};
use serde_json::Value;
use tokio::process::Command;

use super::volume::{File, MediaInput};

pub(crate) use heya_media::{
    dolby_vision_tags,
    probe::{
        FORMATS, LimitedFile, MAX_LYRICS, Stopped, dolby_vision, dolby_vision_tag, embedded_lyrics,
    },
};

struct Background;

impl Tools for Background {
    fn command(&self, program: &str) -> Command {
        crate::background::tool(program)
    }

    fn turn(&self, limit: Duration) -> impl Future<Output: Send> + Send {
        crate::background::turn(limit)
    }
}

pub(crate) async fn output(command: Command, limit: u64) -> Result<Option<Vec<u8>>> {
    probe::output(&Background, command, limit, SHORT).await
}

pub(crate) async fn output_with_timeout(
    command: Command,
    limit: u64,
    budget: Duration,
) -> Result<Option<Vec<u8>>> {
    probe::output(&Background, command, limit, budget).await
}

/// For work whose failure has to be explained.
pub(crate) async fn output_or_reason(
    command: Command,
    limit: u64,
    budget: Duration,
) -> Result<Vec<u8>> {
    probe::output_or_reason(&Background, command, limit, budget).await
}

pub(crate) async fn verify(input: &MediaInput) -> Result<bool> {
    probe::verify(&Background, input).await
}

pub(crate) async fn read(file: &File) -> Result<Value> {
    probe::read(&Background, file).await
}

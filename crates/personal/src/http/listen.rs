use super::*;
use ::server::http::listen::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with, put_with},
};
use axum::{Json, extract::DefaultBodyLimit};
use client::protected;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/radio",
            get_with(stations, |op| {
                protected(op)
                    .id("listRadioStations")
                    .tag("Listen")
                    .summary("List the account's radio stations")
                    .response::<200, Json<Page<Station>>>()
            })
            .post_with(add_station, |op| {
                protected(op)
                    .id("saveRadioStation")
                    .tag("Listen")
                    .summary("Save a radio station by its address")
                    .response::<200, Json<Station>>()
            }),
        )
        .api_route(
            "/v1/radio/{id}/favorite",
            put_with(favorite, |op| {
                protected(op)
                    .id("favoriteRadioStation")
                    .tag("Listen")
                    .summary("Set a radio station favorite")
                    .response::<200, Json<Station>>()
            }),
        )
        .api_route(
            "/v1/radio/{id}",
            delete_with(remove_station, |op| {
                protected(op)
                    .id("deleteRadioStation")
                    .tag("Listen")
                    .summary("Delete a radio station")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/radio/plays",
            get_with(plays::recent, |op| {
                protected(op)
                    .id("listRadioPlays")
                    .tag("Listen")
                    .summary("List the stations that the account played most recently")
                    .response::<200, Json<Vec<plays::Play>>>()
            })
            .post_with(plays::record, |op| {
                protected(op)
                    .id("recordRadioPlay")
                    .tag("Listen")
                    .summary("Note that a station started to play")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/radio/now-playing",
            get_with(nowplaying::now_playing, |op| {
                protected(op)
                    .id("radioNowPlaying")
                    .tag("Listen")
                    .summary("Read the title that a radio stream names now, or null")
                    .response::<200, Json<Option<nowplaying::NowPlaying>>>()
            }),
        )
        .api_route(
            "/v1/radio/directory/{stationuuid}/click",
            post_with(directory::click, |op| {
                protected(op)
                    .id("reportRadioClick")
                    .tag("Listen")
                    .summary("Tell the radio directory that one of its stations was played")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/podcasts/preview",
            get_with(preview::preview, |op| {
                protected(op)
                    .id("previewPodcast")
                    .tag("Listen")
                    .summary("Read a public feed without following it")
                    .response::<200, Json<preview::PreviewFeed>>()
            }),
        )
        .api_route(
            "/v1/radio/directory",
            get_with(stations::stations, |op| {
                protected(op)
                    .id("searchRadioDirectory")
                    .tag("Listen")
                    .summary("Search the stations of the public radio directory")
                    .response::<200, Json<stations::StationDirectory>>()
            }),
        )
        .api_route(
            "/v1/radio/directory/countries",
            get_with(stations::countries, |op| {
                protected(op)
                    .id("listRadioCountries")
                    .tag("Listen")
                    .summary("List the countries that have radio stations")
                    .response::<200, Json<Vec<stations::DirectoryCountry>>>()
            }),
        )
        .api_route(
            "/v1/radio/directory/languages",
            get_with(stations::languages, |op| {
                protected(op)
                    .id("listRadioLanguages")
                    .tag("Listen")
                    .summary("List the languages of the radio stations")
                    .response::<200, Json<Vec<stations::Group>>>()
            }),
        )
        .api_route(
            "/v1/radio/directory/genres",
            get_with(stations::genres, |op| {
                protected(op)
                    .id("listRadioGenres")
                    .tag("Listen")
                    .summary("List the genres of the radio stations")
                    .response::<200, Json<Vec<stations::Group>>>()
            }),
        )
        .api_route(
            "/v1/radio/directory/{id}/names",
            get_with(stations::names, |op| {
                protected(op)
                    .id("listRadioStationNames")
                    .tag("Listen")
                    .summary("List the names that administrators gave a station")
                    .response::<200, Json<Vec<String>>>()
            })
            .post_with(stations::add_name, |op| {
                protected(op)
                    .id("addRadioStationName")
                    .tag("Listen")
                    .summary("Give a station another name that a search finds")
                    .response::<204, ()>()
            })
            .delete_with(stations::remove_name, |op| {
                protected(op)
                    .id("removeRadioStationName")
                    .tag("Listen")
                    .summary("Take a name away that an administrator gave a station")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/podcasts/directory",
            get_with(directory::podcasts, |op| {
                protected(op)
                    .id("searchPodcastDirectory")
                    .tag("Listen")
                    .summary("Search the public podcast directory, or read its chart")
                    .response::<200, Json<Vec<directory::DirectoryPodcast>>>()
            }),
        )
        .api_route(
            "/v1/podcasts",
            get_with(podcasts, |op| {
                protected(op)
                    .id("listPodcasts")
                    .tag("Listen")
                    .summary("List the account's podcasts")
                    .response::<200, Json<Page<Podcast>>>()
            })
            .post_with(add_podcast, |op| {
                protected(op)
                    .id("importPodcast")
                    .tag("Listen")
                    .summary("Import a public HTTPS podcast feed")
                    .response::<200, Json<Podcast>>()
            }),
        )
        .api_route(
            "/v1/podcasts/episodes",
            get_with(all_episodes, |op| {
                protected(op)
                    .id("listAllPodcastEpisodes")
                    .tag("Listen")
                    .summary("List episodes of all podcasts that the account follows")
                    .response::<200, Json<Page<store::Listed>>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/subscription",
            put_with(subscription, |op| {
                protected(op)
                    .id("setPodcastSubscription")
                    .tag("Listen")
                    .summary("Set a podcast subscription")
                    .response::<200, Json<Podcast>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/refresh",
            post_with(refresh, |op| {
                protected(op)
                    .id("refreshPodcast")
                    .tag("Listen")
                    .summary("Import current episodes from a saved feed")
                    .response::<200, Json<Podcast>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}",
            get_with(show, |op| {
                protected(op)
                    .id("podcast")
                    .tag("Listen")
                    .summary("Read the account's episode counts and next podcast episode")
                    .response::<200, Json<store::ProgressSummary>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}",
            delete_with(remove_podcast, |op| {
                protected(op)
                    .id("deletePodcast")
                    .tag("Listen")
                    .summary("Delete a podcast and its episode progress")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/played",
            put_with(played, |op| {
                protected(op)
                    .id("markPodcastPlayed")
                    .tag("Listen")
                    .summary("Mark all saved episodes of a podcast played or unplayed")
                    .response::<200, Json<Played>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/played/undo",
            post_with(bulk::undo_show, |op| {
                protected(op)
                    .id("undoPodcastPlayed")
                    .tag("Listen")
                    .summary("Restore podcast positions that have not changed since the edit")
                    .response::<200, Json<bulk::Restored>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/episodes",
            get_with(episodes, |op| {
                protected(op)
                    .id("listPodcastEpisodes")
                    .tag("Listen")
                    .summary("List a page of podcast episodes")
                    .response::<200, Json<Page<Episode>>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/episodes/{episode_id}/progress",
            put_with(progress, |op| {
                protected(op)
                    .id("savePodcastProgress")
                    .tag("Listen")
                    .summary("Save one episode's playback position")
                    .response::<200, Json<Progress>>()
            }),
        )
        .api_route(
            "/v1/podcasts/{id}/episodes/{episode_id}/chapters",
            get_with(episode_chapters, |op| {
                protected(op)
                    .id("listPodcastChapters")
                    .tag("Listen")
                    .summary("List the chapters of a podcast episode")
                    .response::<200, Json<Chapters>>()
            }),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

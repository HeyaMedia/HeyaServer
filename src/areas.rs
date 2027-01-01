pub fn areas() -> server::http::Areas {
    server::http::Areas {
        fallback: heya_compat::http::fallback,
        admin: heya_admin::http::admin::routes,
        metadata_consume: |pool| Box::pin(heya_matching::consume(pool)),
        read_album_series: |pool| Box::pin(heya_matching::read_album_series(pool)),
        read_performers: |pool| Box::pin(heya_matching::read_performers(pool)),
        library_workers: heya_library::register,
        library_maintenance: |pool| Box::pin(heya_library::maintain(pool)),
        sort_reviews: |pool, stop| {
            Box::pin(heya_admin::http::admin::metadata::sort_reviews(pool, stop))
        },
        accept_sure: |pool, stop| {
            Box::pin(heya_admin::http::admin::metadata::accept_sure(pool, stop))
        },
        profile: || heya_personal::http::profile::routes(heya_compat::http::devices()),
        listen: heya_personal::http::listen::routes,
        sonic: heya_personal::http::sonic::routes,
        playback: heya_play::http::playback::routes,
        players: heya_play::http::players::routes,
        rooms: heya_play::http::rooms::routes,
        cast: heya_play::http::cast::routes,
        client: heya_browse::http::client::routes,
        guest_songs: |pool, host, text| {
            Box::pin(heya_browse::http::client::browse::search::guest_songs(
                pool, host, text,
            ))
        },
        people: heya_browse::http::people::routes,
        requests: heya_browse::http::requests::routes,
        upcoming: heya_browse::http::upcoming::routes,
        ai: heya_assistant::http::ai::routes,
        mcp_door: heya_assistant::http::mcp::door,
        mcp: heya_assistant::http::mcp::routes,
        collections: heya_browse::http::collections::routes,
        services: heya_personal::http::services::routes,
    }
}

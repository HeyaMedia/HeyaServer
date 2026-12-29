pub fn areas() -> server::http::Areas {
    server::http::Areas {
        fallback: heya_compat::http::fallback,
        jellyfin_id: heya_compat::http::jellyfin::server_id,
        jellyfin_asker: heya_compat::http::jellyfin::asker,
        subsonic_asker: heya_compat::http::subsonic::asker,
        devices: heya_compat::http::devices,
        admin: heya_admin::http::admin::routes,
        library_workers: heya_library::register,
        library_maintenance: |pool| Box::pin(heya_library::maintain(pool)),
        library_command: |pool, command| Box::pin(heya_library::command(pool, command)),
        library_reindex: |pool, name| Box::pin(heya_library::reindex(pool, name)),
        sort_reviews: |pool, stop| {
            Box::pin(heya_admin::http::admin::metadata::sort_reviews(pool, stop))
        },
        accept_sure: |pool, stop| {
            Box::pin(heya_admin::http::admin::metadata::accept_sure(pool, stop))
        },
        profile: heya_personal::http::profile::routes,
        listen: heya_personal::http::listen::routes,
        sonic: heya_personal::http::sonic::routes,
        playback: heya_play::http::playback::routes,
        players: heya_play::http::players::routes,
        rooms: heya_play::http::rooms::routes,
        cast: heya_play::http::cast::routes,
        client: heya_browse::http::client::routes,
        browse_page: |s, p, q| Box::pin(heya_browse::http::client::browse::page_of(s, p, q)),
        play_stats: |s, p, q| Box::pin(heya_browse::http::client::browse::stats_of(s, p, q)),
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

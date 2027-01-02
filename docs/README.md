# Heya Server documentation

Heya Server plays the films, shows, anime, music and books that you keep at home. These pages explain how to install it, run it, and build something for it.

Are you new here? [Install](install.md) the server, then follow the [first steps](start.md).

## Install

| Page | What it answers |
| --- | --- |
| [Install with containers](install.md) | How do I start a server with Docker Compose, on a NAS or with a graphics card? |
| [Start without containers](operations.md#start-a-new-installation) | How do I run the binary with my own PostgreSQL? |
| [First steps](start.md) | How do I sign in, sort my folders, and get accounts and apps? |
| [Move from Plex or Jellyfin](move.md) | What can I bring along, and how? |

## Use

| Page | What it answers |
| --- | --- |
| [Use the client](https://github.com/HeyaMedia/HeyaClient/blob/main/docs/use.md) | How do I watch, listen and read? Which keys and settings are there? |
| [Libraries](library.md) | How do I add folders, scan them and name files? What happens to missing files? |
| [Fix matches](matching.md) | How do I correct a title that Heya got wrong, or change its picture? |
| [Import playlists and history](import.md) | How do I bring my playlists and plays from Plex, Spotify or YouTube Music? |
| [ListenBrainz and Last.fm](listening-services.md) | How do I send my plays there, and get old ones back? |
| [Lyrics](lyrics.md) | Where do lyrics and their translations come from? |
| [Subtitles from online](subtitles.md) | How do I look up missing subtitles? |
| [Rooms](rooms.md) | How do we watch or listen together? |
| [Requests](requests.md) | How do people ask for titles that the libraries lack? |
| [Apps for Jellyfin](jellyfin-apps.md) | Which films and TV apps work, and how do I connect one? |
| [Apps for Subsonic](music-apps.md) | Which music apps work, and how do I connect one? |
| [Assistant and radio host](assistant.md) | What can an AI provider do in Heya, and what does it learn about me? |
| [AI apps](ai-apps.md) | How do I let an AI app of my own use my library? |

## Run

| Page | What it answers |
| --- | --- |
| [Share with family and friends](sharing.md) | How do I set up accounts, limits for children, a domain and HTTPS? |
| [When something does not work](troubleshooting.md) | What do I check, and where do I ask? |
| [Administer](admin.md) | How do I manage accounts, limits, access from outside, HTTPS and background work? |
| [Operate](operations.md) | How do I back up, restore, update and check a server? Which settings exist? |
| [Network shares](smb.md) | How do I read media from a NAS? |
| [Hardware conversion](hardware.md) | How does Heya use my graphics card? |
| [Sonic analysis](sonic.md) | What does the music analysis do, and what does it need? |

## Develop

| Page | What it answers |
| --- | --- |
| [Contribute](../CONTRIBUTING.md) | How do I start, and what does a good change look like? |
| [Develop](develop.md) | How do I build, run and test a checkout? Where is the code? |
| [Database](database.md) | Which tables are there, and how do they belong together? |
| [Documentation style](STYLE.md) | How do we write these pages? |

## Reference

For developers of clients and scripts. Each server also shows its complete API at `/docs`.

| Page | What it answers |
| --- | --- |
| [Client API](client.md) | How does a client sign in, play and save progress? Start here. |
| [Browse and search](browse.md) | How do I build Home, a library, a search or a title's page? |
| [Music catalog](music.md) | How do I list songs, moods, contributors and album series? |
| [Mixes, radio and DJs](mixes.md) | How do mixes, stations and queues choose their songs? |
| [Lists and smart lists](lists.md) | How do lists and rules work? |
| [Upcoming and missing titles](upcoming.md) | Which episodes come next, and which are missing? |
| [Playback](playback.md) | When is a video played as it is, copied or converted? Where do skip markers come from? |
| [Song playback](music-playback.md) | How do loudness, transitions and smaller copies work? |
| [Profile](profile.md) | How do preferences, playlists, the queue and the history work? |
| [Live events](events.md) | How does a client learn about changes, or control another player? |
| [Artwork](artwork.md) | Where does a picture come from, and how do I ask for a size? |
| [Radio and podcasts](listen.md) | How do stations, subscriptions and episodes work? |
| [Administration API](admin-api.md) | Which requests manage a server? |
| [Metadata](enrichment.md) | What does the server ask Heya Metadata, and how does it match a title? |
| [Music matching](music-matching.md) | How does the server find the release of an album? |

<p align="center">
  <img src="docs/images/home.webp" alt="The home page of Heya in dark colors: a large picture of the film Sintel with a button to resume it, and a row of titles to continue below" width="100%">
</p>

# Heya Server

Heya is a media server for your home. It brings your films, series, anime, music and books together, and plays them on your computers and in your browser.

[Install](#run-it-in-five-minutes) · [Apps](#get-an-app) · [Documentation](docs/README.md) · [Changes](CHANGELOG.md) · [Contribute](CONTRIBUTING.md)

## What it does

**Films, series and anime**

- Plays a file as it is where the app can. Otherwise it converts the file, with NVIDIA, Intel, AMD or Apple graphics when they are there.
- Skips intros, recaps and credits.
- Knows the next episode of every series that you started, and which episodes are missing.
- Tells you who is on screen.

**Music**

- Plays albums without gaps, songs at an equal loudness, and lyrics that follow the song.
- Listens to your songs and finds others that sound alike. From that it makes mixes and radio stations.
- Plays internet radio and podcasts.
- Takes over playlists and history from Plex, Spotify, YouTube Music, ListenBrainz and Last.fm.

**Books**

- Reads EPUB and CBZ comics, and plays audiobooks. Every device keeps your place.

**For everybody at home**

- Each person has an account, with their own history, lists and libraries, and an age limit if you want one.
- You can watch or listen together, share playlists, and move what plays to another device.

**Yours**

- Your files and your history stay at home. Heya does not change a media file on its own.
- It reads local folders, and network shares without mounting them.
- Many apps for Jellyfin and Subsonic work with it, when you turn that on.
- AI features are optional, off at first, and use a provider of your choice.

<table>
  <tr>
    <td width="50%"><img src="docs/images/film.webp" alt="The page of the film Sintel, with its poster, description, Play button, and facts about its video and sound"></td>
    <td width="50%"><img src="docs/images/series.webp" alt="The page of a documentary series about the planets, with a large picture of Saturn, the next episode and two seasons"></td>
  </tr>
  <tr>
    <td><img src="docs/images/music.webp" alt="The music page, with five mixes on colorful covers, and a row of playlists"></td>
    <td><img src="docs/images/player.webp" alt="The large music player, with the album cover, the song's waveform and the songs that come next"></td>
  </tr>
</table>

The films in these pictures are open films by the [Blender Foundation](https://studio.blender.org/films/) and inventions. [Pictures](docs/images/SOURCES.md) names every source.

## Run it in five minutes

You need a computer with [Docker](https://docs.docker.com/engine/install/) and a folder with media.

1. Download two files into an empty folder:

   ```sh
   curl -O https://raw.githubusercontent.com/HeyaMedia/HeyaServer/main/compose.yaml
   curl -o .env https://raw.githubusercontent.com/HeyaMedia/HeyaServer/main/.env.example
   ```

2. In `.env`, set `POSTGRES_PASSWORD` to a new long password, and `MEDIA` to your media folder.
3. Start Heya, and read the one-time code for the first sign-in:

   ```sh
   docker compose up -d
   docker compose logs heya
   ```

4. Open `http://localhost:3070`, enter the code and add your first library.

You can also name the administrator and the libraries in `.env`, and [start without a browser](docs/install.md#start-without-a-browser).

Titles, texts and pictures come from [heya.media](https://heya.media). It is open to everybody and needs no account.

Then follow the [first steps](docs/start.md). The [install guide](docs/install.md) explains NAS systems, graphics cards and updates.
Do you come from Plex or Jellyfin? See [what you can bring along](docs/move.md).

## Get an app

The server brings the browser version along. The native app for macOS, Windows and Linux plays more formats and sounds better: [download it here](https://github.com/HeyaMedia/HeyaClient/releases).

There is no app for phones, tablets or TVs yet. Apps for Jellyfin and Subsonic can fill that gap for now. See [which of them work](docs/jellyfin-apps.md).

## How the parts fit together

| Part | What it does |
| --- | --- |
| **Heya Server** (here) | Runs in your home. Knows your files, accounts and history, and plays your media. |
| [Heya Client](https://github.com/HeyaMedia/HeyaClient) | The app that you see, on the desktop and in the browser. |
| [Heya Metadata](https://github.com/HeyaMedia/HeyaMetadata) | The service behind heya.media. Knows films, series, artists and books, but not your files. |
| [Heya Models](https://github.com/HeyaMedia/HeyaModels) | The models with which the server listens to music. |

## Where it stands

Heya is young. One developer builds it, together with AI agents, and it changes quickly. Back up the database before you update, and expect rough edges.

## Help us

- Something is wrong or missing? [Open an issue](https://github.com/HeyaMedia/HeyaServer/issues).
- You want to change the code or the guides? [Contribute](CONTRIBUTING.md) explains how to start.
- You speak one of its languages well? The [client](https://github.com/HeyaMedia/HeyaClient/blob/main/docs/translations.md) has 22 of them, translated by machine.

## License

[MIT](LICENSE). The container images carry [other programs](LICENSES.md) with their own licenses.

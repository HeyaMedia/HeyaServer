# Artwork

Heya stores the posters, covers and other pictures of your titles and serves them in the size that a client needs. This page explains where a picture comes from, how a client asks for it, and how much space the pictures take.

An administrator can [choose another picture](matching.md#edit-details-and-pictures) for a title.

## Contents

- [Contract](#contract)
- [Pictures of providers](#pictures-of-providers)
- [Album covers](#album-covers)
- [Local extras](#local-extras)
- [Storage](#storage)
- [Defaults](#defaults)
- [Failure modes](#failure-modes)

## Contract

Use `GET /v1/items/{id}/artwork/{role}?w={width}&v={rev}` with the session in the `Authorization` header. The server looks up artwork for the item and role.

The server selects the nearest supported width. Ties use the smaller width. Previews keep the source aspect ratio and use the original width for smaller images.

Use the path from browsing when available. Change `w` for the display size and keep `v` from the original path.

`preview_url` builds the path with the first 12 hexadecimal digits of SHA-256 over `role + "\n" + source identity`. Use the selected provider URL as the provider identity. For a scanned file, use `file:{file_id}:{size}:{mtime}` with decimal bytes and nanoseconds.

For movies, series, seasons and episodes, the server checks sources in this order.

1. Use the artwork that an administrator chose in Heya.
2. Read matching sidecars from the scanned inventory.
3. Choose artwork from the stored metadata snapshot. Use its stored original, or download the original once.

For music and books, a chosen or downloaded image comes before the sidecars. The server then extracts a cover from eligible audio, CBZ, or EPUB sources.

These files in the folder of an artist, a film or a series have a place of their own. For a film the name of its file can stand before them, such as `Film (2006)-clearart.png`. The names are those of Kodi.

| File | Role | For |
| --- | --- | --- |
| `clearart` or `art` | `clearart` | Artist, film, series |
| `banner` | `banner` | Artist, film, series |
| `cutout` | `cutout` | Artist |
| `landscape` | `wide` | Artist |

They go before the pictures of others. The folder of an album has none of them.

An administrator can choose a picture of the catalog, a picture file in the folder of the item, or upload one. A chosen file that is gone gives its place back to the automatic picture. An artist also has the kinds `cutout`, `clearart`, `banner` and `wide`.

Several backdrops can be chosen, at most 24. The first is the main one, and the others change softly in this order. Without such a choice, Heya takes all backdrops, the chosen one first.

A season poster is `season01-poster` in the series folder. The specials season also accepts `season-specials-poster`. An episode still is the file name with `-thumb`.

Audio covers include ID3 APIC, FLAC PICTURE, and MP4 `covr`. A CBZ uses its ComicInfo front cover or first image. An EPUB uses its package manifest's `cover-image` property or `meta name="cover"` entry.

The response contains WebP. Opaque artwork uses quality 82. Logos and images with transparency use lossless WebP. Responses include a strong `ETag` over the output bytes and `Vary: Authorization`.

Send `If-None-Match` to revalidate an existing preview. A matching preview returns HTTP 304. Successful responses use `Cache-Control: private, max-age=604800`. The server adds `immutable` when `v` matches the source revision.

## Pictures of providers

Answers name a provider's picture with an address of this server. The request never contains the provider's address.

| Picture | Address |
| --- | --- |
| Cast and crew of a credited person, search hits and the person page | `/v1/people/{id}/artwork/portrait?w=320&v={rev}` |
| Other pictures in an item's details: cast, crew and similar artists from the provider, related titles, discography covers and trailer thumbnails | `/v1/items/{id}/artwork/{role}?w={width}&v={rev}&pick={rev}` |

A portrait address reads the picture from the person, and needs a title of that person in a granted library. A `pick` address needs access to the item. When the server names such a picture, it writes the source to `addresses/{item id}/{rev}` in the artwork folder. The route reads that file and downloads nothing that the server did not write down.

These pictures keep no original. The server downloads the provider's size nearest to the requested width and stores the preview, within the size limit. The previews of a `pick` address are in the item's folder, so `cleanup` removes them with the title. `cleanup` also removes the addresses of deleted items.

### Pictures of no title

Match candidates, artwork choices, season numbering, music videos, radio stations and podcasts use `/v1/pictures/artwork/{role}?w={width}&v={rev}&pick={rev}`.
Any signed-in account can read these public pictures. The server writes each source to `addresses/00000000-0000-0000-0000-000000000000` when an answer names it.
`cleanup` removes an address that no answer has named for 30 days.

A provider's picture comes from the provider list. A station logo or a podcast cover comes from any public HTTPS host, with the address checks of the [feed importer](listen.md#failure-modes).
The server reads at most 12 MiB in five seconds. It draws an SVG picture of at most 2 MiB at the requested width.
A drawing can use no file, address or font, and only raster pictures written into it, up to 16 million pixels together.
`POST /v1/radio` accepts one of these addresses as `image_url` and saves the source behind it.

## Album covers

An album that shows a Discogs picture can take a better picture of the same artwork. `heya library covers` lists the changes; `--apply` writes them.

The candidates are the picture that most songs carry, the folder picture and a known Cover Art Archive front. A candidate must look like the present cover. It must not be smaller, and it must be clearly sharper.

A cover chosen by hand never changes. When the provider gives a new cover, the choice stays until the daily cleanup has judged the two. A new picture that is good and not from Discogs wins. A Discogs picture wins unless the chosen one is clearly better. A picture that cannot be fetched is judged another time. To undo a change, delete the album's row in `music_cover_choices`. While a chosen file cannot be read, the provider picture stands in and clients keep it for one minute.

## Local extras

Each entry in the `extras` of a movie, series or season has a `picture` path, or `null` while the server has no picture. The path is the `still` route of the movie or series with `extra={file_id}`. Access follows the library grant of that item.

Reading the item asks for the missing pictures. The server makes two at a time, so read the item again after a few seconds. Work hours do not apply, and no background job walks the library. The queue holds 256 pictures. A later read asks for the rest.

A picture is a frame from the [seek preview](playback.md) frame grabber, up to 480 pixels wide. The server takes it at 12% of the length. It passes over dark and plain frames and tries 18%, 30%, 50% and 70%. If all are dark or plain, it keeps the one with the most detail.

The frame is stored as `extra {file_id}.jpg` in the item folder, and a changed video gets a new one. A failed video is tried again after ten minutes or a restart. When FFmpeg ran and made no picture, the server counts a failure in `extra {file_id}.failed`, at most one an hour. After three, the picture stays `null` until the video changes.

## Storage

All artwork is in the `artwork` folder of `HEYA_DATA_DIR`. Each item has one folder below the folder for its kind.

```text
artwork/
  movies/
    Harbor (2019) [1a2b3c4d]/
      manifest.json
      poster.jpg
      backdrop.jpg
      logo.png
      sizes/poster-320.webp
  tv/
    Night Ferry (2016) [9f8e7d6c]/
      poster.jpg
      Season 01/
        poster.jpg
        Episode 03/still.jpg
  music/
    Example Artist [5a6b7c8d]/
      portrait.jpg
      First Album (2001) [2b3c4d5e]/cover.jpg
```

The kind folders are `movies`, `tv`, `anime`, `music`, `books`, and `audiobooks`. Albums are in their artist folder. Seasons are in their series folder, and episodes are in their season folder.

A folder name contains the display title, the year when known, and the first 8 hexadecimal digits of the item ID. The display title comes from local edits, then the metadata snapshot, then the scanned title. Seasons use `Season 01` or `Specials`. Episodes use `Episode 03`.

Names do not contain `/ \ : * ? " < > |` or control characters. Names do not start or end with dots or spaces. The title part has at most 100 bytes. An empty title becomes `Untitled`.

### Originals

The server downloads each provider image once. It tries the provider's original size first, then smaller sizes, then the URL from the snapshot. The 20 MB and decode limits apply to each attempt.

The original keeps its source format, for example `poster.jpg` or `logo.png`. The server extracts an embedded cover once and stores it the same way. Sidecars stay next to the media. The server reads a sidecar in place and stores only its sizes.

`manifest.json` records the item ID. For each role, it records the source identity, the SHA-256 of the original, and the stored file. When the source identity changes, the server replaces the original and deletes the sizes of that role.

### Sizes

Each preview is stored as `sizes/{role}-{width}.webp` in the item folder. A new width comes from the stored original and does not download the source again.

### Tracks

Tracks do not get folders. Track artwork uses the album folder. A track with the same source or the same image as an album original uses that original and its sizes. Other track covers use the track's short ID, for example `cover [1a2b3c4d].jpg`.

### Renames and cleanup

When a title changes, the next request finds the old folder by its `[id]` suffix and renames it. The hourly `cleanup` task also renames folders after title changes.

The `cleanup` task deletes the folder of each item that no longer exists. It also deletes folders below the wrong parent. A later request creates a deleted folder again when the item still exists.

Each `cleanup` run walks the tree for at most four seconds. The next run continues after the last folder that the previous run checked. An unavailable item keeps its folder until Heya deletes the item.

### Background preparation

The worker prepares common sizes for new artwork and older library items: posters at 320, covers at 480, portraits at 320, backdrops at 1280, logos at 640 and stills at 640. It waits while someone plays, or asked for a picture in the last minute.

To prepare the whole library again, such as after raising the size limit, delete `artwork/.warm-cursor`. The worker tries a failed picture again after 11 minutes, up to three times in total.

Browsing can still request any size while the queue is busy or paused. When the size limit evicts a preview, the next request can regenerate it from the stored original.

### Shared access

Several processes can use the same folder. Each write goes to a temporary file in the target folder and then replaces the target. A failed or interrupted write leaves the previous file in place.

## Defaults

Supported widths are 96, 160, 240, 320, 480, 640, 960, 1280, and 1920 pixels.

| Role | Default width |
| --- | ---: |
| `poster` | 480 |
| `cover` | 480 |
| `portrait` | 320 |
| `still` | 640 |
| `backdrop` | 1280 |
| `logo` | 640 |

| Setting | Default | Effect |
| --- | --- | --- |
| `HEYA_DATA_DIR` | `.data` in the working directory | Stores artwork in its `artwork` folder. |
| `HEYA_ARTWORK_CACHE_BYTES` | `8589934592` | Limits the total size of all `sizes` folders. The server deletes the least recently used sizes first. Originals do not count toward this limit. Set `0` to store no sizes. |

Each server process counts the stored sizes in the background after its first artwork request. Eviction starts when that count is complete. A change of the output format or encoder deletes the stored sizes during that count.

Concurrent requests for the same source, role, and width share one render. All widths of one source share one download. The server allows half the available CPU count for resizing, with a minimum of one. Failed sources are cached for ten minutes.

Provider downloads use HTTPS and a host allowlist. The allowlist also covers HTTPS redirects to Cover Art Archive storage.
The server allows four seconds for provider images so it can still try local sources. It keeps the last second of that time for the URL from the snapshot.
Each download can contain at most 20 MB.

The server checks each source's image signature and limits decoding to 12,000 pixels per dimension and 64 million pixels total. Supported inputs include JPEG, PNG, GIF, WebP, and BMP.

## Failure modes

| Status | Code | Condition |
| --- | --- | --- |
| 400 | `invalid_input` | The path uses an unknown role or the query contains invalid input. |
| 401 | `invalid_session` | The request lacks an active bearer session. |
| 404 | `not_found` | The item does not exist or the account lacks its library grant. |
| 404 | `artwork_missing` | The selected role has no usable source. |

If a source fails download or decode, the server tries the next source. It serves a generated preview even if it cannot write the item folder. If an original or `manifest.json` is missing, the server gets the original again on the next request.

## Source

- [Preview route](../src/http/client/artwork.rs)
- [Background preparation](../src/jobs/media/artwork.rs)
- [Item folders and cleanup](../src/http/client/artwork/library.rs)
- [Shared renders and the size limit](../src/http/client/artwork/cache.rs)
- [Provider image rules](../src/http/client/artwork/provider.rs)
- [TMDB image sizes](https://developer.themoviedb.org/docs/image-basics)
- [Cover Art Archive sizes and redirects](https://musicbrainz.org/doc/Cover_Art_Archive/API)
- [Fanart.tv image previews](https://api.fanart.tv/)

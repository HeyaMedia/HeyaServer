# Checks for the compatible APIs

These tools show how Jellyfin clients behave and whether Heya answers like a real Jellyfin server.
They need Python 3, Docker and `ffmpeg`. None of them belongs to the server.

| File | Purpose |
| --- | --- |
| `samples.py` | Builds a small invented library, about 36 MB |
| `reference.py` | Runs a command beside a real Jellyfin 12.4, then removes that server |
| `compare.py` | Walks a server as Infuse does. Saves the answers, or reports what differs from saved ones |
| `heya_server.py` | Runs a command beside a separate Heya server with an empty database, then removes both |
| `check_sign_in.py` | Checks how apps sign in: tokens, limits on wrong passwords and what ends a sign-in |
| `check_lists.py` | Checks lists, titles and pictures, and that they stay hidden without a right to the library |
| `check_marks.py` | Checks watched marks, saved titles, reports of players and the answer before playing |
| `check_apps.py` | Asks what the sources of five apps ask, and reads the answers as strictly as they do |
| `check_live.py` | Checks the live connection of an app: what it says, to whom, and what ends it |
| `check_remote.py` | Checks how one app controls another of the same account, that nobody else can, and the pictures over the seek bar |
| `live.py` | A small client for the live connection, for the two checks above |
| `kits.py` | Reads the data models in the kits that those apps use |
| `check_age.py` | Checks that a title above the age limit stays hidden in every route, also through its files and people |
| `check_streams.py` | Checks files, their parts and signed IDs, and what ends them |
| `check_pictures.py` | Checks pictures that an app asks for without a token, and what ends that |
| `check_subtitles.py` | Checks the subtitles beside a film and the text tracks inside it |
| `check_convert.py` | Checks the streams that Heya converts for an app: quality, tracks, limits, and what ends them |
| `check_songs.py` | Checks music through the Jellyfin API: lists, sorting, playing, lyrics, playlists, mixes, and who may load a file |
| `check_finamp.py` | What Finamp asks, read as strictly as its own code reads it. `HEYA_FINAMP` names a folder with its sources |
| `check_music.py` | Checks the Subsonic API in XML and JSON: sign-in, lists, playing, marks, playlists, lyrics and rights |
| `check_web.py` | Checks that Heya's own pages and the apps' addresses do not get in each other's way |
| `record.py` | Runs a separate Heya server for a client in the home network and records it |
| `proxy.py` | Records what a client asks. It replaces passwords, tokens, names and addresses |

## Compare Heya with Jellyfin

1. Build the library: `python3 samples.py /tmp/samples`
2. Save the real answers: `python3 reference.py /tmp/samples -- python3 compare.py save /tmp/real.json`
3. Compare a built Heya: `python3 heya_server.py ../../../target/debug/heya /tmp/samples -- python3 compare.py check /tmp/real.json`

To check another server, set `JELLYFIN_URL`, `JELLYFIN_USER` and `JELLYFIN_PASSWORD` and run `compare.py` alone.

Run each `check_*.py` in the same way.
`check_convert.py` needs a library of its own: `python3 samples.py /tmp/conversion --conversion`.
`check_web.py` also needs the folder of a built web client in `HEYA_TEST_WEB`.
`check_apps.py` needs the sources of the kits. Its first lines name the folders.
Run `check_live.py` a second time with `HEYA_TEST_SLOW=1`. It then waits a minute for the message about a new film.
It does not show that an app works. Only a run of the app does.
`check_music.py` compares each answer with the OpenSubsonic description when `HEYA_OPENSUBSONIC` names its `openapi` folder.

The walk changes the watched state of one episode. Do not run it against a server that people use.

## Record a client

To try a client on invented films, run `python3 record.py ../../../target/debug/heya /tmp/samples /tmp/client.jsonl`.
It prints the address and the password. Control-C ends it and removes the server.

To record a server that runs already:

1. Start the proxy: `python3 proxy.py http://127.0.0.1:8096 --listen 0.0.0.0:8097 --out infuse.jsonl`
2. Add the server in the client with the address of this computer and port 8097.
3. Read the file before you share it. A secret in an unexpected place can remain.

## Verification

Run `python3 -m unittest` in this folder.

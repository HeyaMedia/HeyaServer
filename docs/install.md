# Install with containers

Run Heya Server and its database with Docker Compose. The server also serves the browser client.

## Prerequisites

- Docker Engine with Compose.
- A media folder that the container user `10001` can read.
- A [Heya Metadata](https://github.com/HeyaMedia/HeyaMetadata) service and its token, for matching.

Choose an image. The version tags, such as `0.1.0` and `0.1.0-cuda`, stay fixed.

| Image tag | Platforms | Use |
| --- | --- | --- |
| `latest` | AMD64, ARM64 | CPU, Intel and AMD hosts, with VA-API and Quick Sync conversion |
| `latest-cuda` | AMD64 | NVIDIA CUDA analysis and NVENC conversion |
| `latest-openvino` | AMD64 | Intel OpenVINO analysis on integrated and Arc graphics |

## Procedure

1. Save this file as `compose.yaml` in an empty folder.

```yaml
name: heya
x-heya: &heya
  image: ghcr.io/heyamedia/heya-server:latest
  environment:
    HEYA_DATABASE_URL: postgres://heya@db:5432/heya
    PGPASSWORD: ${POSTGRES_PASSWORD:?}
    HEYA_METADATA_URL: ${HEYA_METADATA_URL:-http://127.0.0.1:3071}
    HEYA_METADATA_TOKEN: ${HEYA_METADATA_TOKEN:-}
    HEYA_WORKER: "true"
    HEYA_CRON: "true"
  volumes:
    - data:/var/lib/heya
    - /path/to/media:/media:ro

services:
  db:
    image: pgvector/pgvector:0.8.7-pg19-trixie
    restart: unless-stopped
    environment:
      POSTGRES_DB: heya
      POSTGRES_USER: heya
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?}
    volumes:
      - db:/var/lib/postgresql
    healthcheck:
      test: ["CMD", "pg_isready", "-h", "127.0.0.1", "-U", "heya", "-d", "heya"]
      interval: 5s
      retries: 20
  migrate:
    <<: *heya
    command: migrate
    depends_on:
      db:
        condition: service_healthy
  heya:
    <<: *heya
    restart: unless-stopped
    ports:
      - "3070:3070"
    depends_on:
      migrate:
        condition: service_completed_successfully

volumes:
  data:
  db:
```

2. Replace `/path/to/media` with your media folder.
3. Create a `.env` file with `POSTGRES_PASSWORD`.
4. Add `HEYA_METADATA_URL` and `HEYA_METADATA_TOKEN` to `.env` for matching.
5. Run `docker compose up -d`.
6. Run `docker compose exec heya heya setup` to create the administrator.

A new server asks TheIntroDB and AniSkip for the times of intros and credits. They see the titles in your video libraries and the server's address. You can [turn this off](playback.md#skip-markers) before you add a library.

### Use Intel or AMD graphics

1. Run `stat -c %g /dev/dri/renderD128` on the host.
2. Add these lines to the `heya` service, with that group number.
3. For OpenVINO analysis, also change the image tag to `latest-openvino`.

```yaml
    devices:
      - /dev/dri:/dev/dri
    group_add:
      - "993"
```

### Use NVIDIA graphics

1. Install NVIDIA driver 580 or later and the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html).
2. Change the image tag to `latest-cuda`.
3. Add these lines to the `heya` service.

```yaml
    deploy:
      resources:
        reservations:
          devices:
            - driver: nvidia
              count: all
              capabilities: [gpu]
```

## Verification

1. Open `http://SERVER:3070` in a browser and sign in.
2. Run `docker compose exec heya heya hardware` to list the conversion devices.
3. Add a library with the folder `/media` or a folder below it.

## Recovery

- Run `docker compose logs migrate heya` if the server does not start.
- Back up the database before you upgrade. See [operations](operations.md).
- To upgrade Heya, run `docker compose pull` and `docker compose up -d`.

### Move an installation from PostgreSQL 18 to 19

New installations start with PostgreSQL 19. An installation on 18 keeps working, so leave its `image` line as it is until you move.
PostgreSQL 19 does not read the files of 18. If you change only the image, it starts with an empty database beside the old one.

1. Run `docker compose stop heya`.
2. Run `docker compose exec -T db pg_dump -U heya -Fc heya > heya.dump`.
3. Run `docker compose exec -T db pg_restore --list < heya.dump` and check that it lists the tables.
4. Change the `db` image in `compose.yaml` to `pgvector/pgvector:0.8.7-pg19-trixie`.
5. Run `docker compose up -d --wait db`.
6. Run `docker compose exec -T db pg_restore -U heya -d heya --no-owner --exit-on-error < heya.dump`.
7. Run `docker compose exec db vacuumdb -U heya -d heya --analyze-only`. Without it, long lists open slowly.
8. Run `docker compose up -d` and sign in.

The volume keeps the files of 18 in the folder `18/docker`. To go back, restore the old `image` line and run `docker compose up -d`.
Going back loses what was added after the move. Delete the folder and `heya.dump` when you no longer need them.

The image sets `HEYA_WEB_DIR` to the browser client. Set it to an empty value to serve the API only.
Use HTTPS through a reverse proxy when you connect from another network.
Do not keep the full addresses in the access log of the proxy. Jellyfin and Subsonic apps send their sign-in in some of them.

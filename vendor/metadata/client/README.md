# Heya metadata client

This Rust library calls the API of Heya Metadata. Heya Server uses it.

`heya-metadata-client` uses the request and response types in `heya-metadata-api`. Pass the service address to `Client::new`. Anyone with a receipt ID can read its result, so keep IDs on your server. Use HTTPS for remote deployments. The standalone client has no SQLx or River dependency.

## Try it through Heya

With [Heya Server](https://github.com/HeyaMedia/HeyaServer) installed, use its `heya metadata` commands. The default root is `http://127.0.0.1:3071`. Override it with `HEYA_METADATA_URL` or `heya metadata --url URL`.

```sh
heya metadata search 'Ado' --kind artist
heya metadata anime-titles '呪術廻戦'
heya metadata recording-matches "$RECORDING_ID"
heya metadata get "$ID" --language en-US
heya metadata sources "$ID"
heya metadata links "$ID" --relation release_group
heya metadata discography "$ID"
```

These commands use the metadata service without connecting to Heya's own database.
A record read can queue missing details for verified provider IDs.
For an uncached linked record, `heya metadata get` returns the pending request ID and retry delay.
Search and status checks stay passive.

## Limits and pacing

The service publishes a queue limit for lookups that wait on providers and a limit on requests in progress. `Client::limits` reads them, and every lookup answer updates them. All clients of one server root share one pacer, so requests wait for a free slot.

Mark unattended work with `Client::background`. It leaves 10 queue places and 4 request slots for what a person asks for. When the queue has no place, its lookup is still answered from what the service holds. One that needs a new provider request records nothing and returns `Error::Service` with code `needs_place`. After a 429 from the service, background lookups are held for `Retry-After`, and `Client::take_refusal` reports the hold once. A service without published limits gets at most 4 lookups and 12 requests at once.

A background client gathers its lookups, receipts, saved searches and record reads for a short time and sends them as one exchange. It waits 50 ms for record reads, 100 ms for lookups and 1 second for searches. It reads records, links and bulk trees from [complete documents](../../docs/api.md#many-questions-at-once-whole-documents), each loaded once and held in memory. Call `keep_documents_in` at the start to keep them in a folder between restarts. `Client::changes` and `Client::lookup_results` make it ask again for the records they name.

## Durable library requests

Persist a `Lookup` and reuse its key on transport errors. `Client::lookup` returns `Submission<LookupResult>`. Save a pending ID before polling `Client::lookup_results` or `Client::lookup_status`. Once ready, read the entity via `Client::record`.

Ask for up to 64 receipt IDs together. Repeat the original lookup when its result is missing. Only `Client::changes` needs a cursor. It stores the returned stream ID and uses the returned `next` as `after`. The [flow guide](../../docs/api.md#library-lookups) covers selection, retention, reset recovery and the Heya consumer.

```no_run
use heya_metadata_client::{Client, Submission, api::Lookup};

async fn submit(client: &Client, stored: &Lookup) -> heya_metadata_client::Result<()> {
    match client.lookup(stored).await? {
        Submission::Complete(result) => println!("{:?}", result.state),
        Submission::Pending(ticket) => println!("Pending {}", ticket.id),
    }
    Ok(())
}
```

## Books and audiobooks

Use `api::BookLookup` for one book edition or recording. Set `details.format` to `Print`, `Ebook` or `Audiobook` through `api::BookFormat`.
Use `Client::lookup_book` with a persisted key. For an existing queue, use `BookLookup::discovery` to prepare `Lookup.evidence`.

Both paths use the same [selection and catalog feeds](../../docs/api.md#book-and-audiobook-lookups).
Read the saved edition through `Client::record`. Match `api::Detail::Book` or `api::Detail::Audiobook` for authors and recording credits.

## One-off discovery

When identifiers are available, send them together. Use a Heya UUID for subsequent reads. For a title-only search, call `Client::search` first. Caller code chooses candidates explicitly.

```no_run
use heya_metadata_client::{Client, Submission, api::Discovery};
use std::time::Duration;

async fn discover(client: &Client) -> heya_metadata_client::Result<()> {
    let input = Discovery {
        kind: "movie".into(),
        ids: [("tmdb".into(), "603".into()), ("imdb".into(), "tt0133093".into())].into(),
        ..Default::default()
    };
    let result = match client.discover(&input).await? {
        Submission::Pending(receipt) => {
            let progress = client.wait(&receipt, Duration::from_secs(30)).await?;
            match progress.state.as_str() {
                "ready" => client.discover(&input).await?,
                "missing" => return Ok(println!("No provider match")),
                "failed" => return Ok(println!("Lookup failed with {:?}", progress.error_code)),
                _ => return Err(heya_metadata_client::Error::Protocol),
            }
        }
        complete => complete,
    };
    match result {
        Submission::Complete(decision) => println!("{:?}", decision),
        Submission::Pending(receipt) => println!("Still pending {}", receipt.id),
    }
    Ok(())
}
```

`Submission::Complete` contains a decision. A resolved decision carries an entity UUID. For `needs_selection`, a local hit has an `id`, while a remote hit has an expiring opaque `candidate` for `Client::resolve`. A timeout stops polling and leaves the server job alone. The client never resubmits automatically.

`Client::record` accepts a saved ETag. An uncached linked item can return `Read::Pending`. Use `Client::wait` on its receipt and read the record again when ready. Handle `Read::Found`, `Read::Unchanged` and `Read::Redirect` separately. The client does not follow arbitrary redirect URLs.

Keep each ETag with its requested locale. Use `available_languages` to choose another [saved translation](../../docs/api.md#languages). Keep `record.language` and `revision` together for batch comparison even when an embedded translation supplies some of the text.

Use `Client::changes` to advance a stored cursor and `Client::batch` to reconcile revisions after `reset_cursor`. A service error carries the HTTP status, machine-readable code and request ID when available.

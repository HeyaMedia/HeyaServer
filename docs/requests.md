# Requests

People can ask for films, series, seasons and albums that the libraries lack.
A separate request service keeps the requests, and a person answers them there. No such service is public yet. Heya works without one.

## Connect the request service

1. In the request service, make a key for programs.
2. In Heya, open **Settings** → **Requests** and enter the address of the service and the key. Heya saves them only when the service takes the key.
3. Give `may_request` to the [accounts](admin.md) that may request.

The address needs HTTPS, or HTTP to a machine of the home network. When the service refuses the address, add the name in the address to the allowed hosts of the service.
Heya calls the service. The service never calls Heya. It learns the number and the name of the account that asks.

## States

| State | Meaning |
| --- | --- |
| `asked` | Waits for a yes in the request service |
| `declined` | Somebody said no. Requesting it again asks anew. |
| `approved` | The service looks for it |
| `loading` | A download is on its way |
| `in_library` | All that was requested is there |

Every two minutes Heya asks the service what changed. When a title has arrived, Heya scans the libraries of its kind, so **Play** appears without waiting for the next scheduled scan.

In the service, an account can be set to go without a yes.

## API

| Route | What it does |
| --- | --- |
| `GET /v1/requests` | Own requests. With `all=true`, an administrator gets those of everybody. `state` says whether the service answers, and `allowed` whether the account may request. |
| `POST /v1/requests` | Requests a title: `{"kind":"movie","tmdb_id":603}`, `{"kind":"series","item_id":"…","seasons":[3]}` or `{"kind":"album","release_group":"…"}`. The same title again gives the same request. |
| `GET /v1/requests/search?q=` | Titles that this account does not have, by name. The words go through the service to heya.media. Send the `record`, `tmdb_id` or `release_group` of a title back to request it. |
| `DELETE /v1/requests/{id}` | Takes a request back, until it is approved. An administrator can remove every request. No file is deleted. |
| `GET`, `PUT`, `DELETE /v1/admin/requests` | Reads, sets or removes the address and the key |

`absent_seasons` of `GET /v1/series/{id}/missing` names the seasons that a series lacks.

An account with an age limit can request only films and series that it would also be shown.
`request_unknown` means that nobody can find the title by this ID yet. `request_refused` gives the reason of the service in `value`.

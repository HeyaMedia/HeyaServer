# Requests

People can ask for films, series, seasons and albums that the libraries lack.
[HeyArr](https://github.com/HeyaMedia/HeyArr) keeps the requests, and a person answers them there. Heya works without it.

## Connect HeyArr

1. In HeyArr, open **Settings**, **Account** and make a key for programs.
2. In Heya, store the address of HeyArr and the key with `PUT /v1/admin/requests`. Heya saves them only when HeyArr takes the key.
3. Give `may_request` to the [accounts](admin.md) that may request.

The address needs HTTPS, or HTTP to a machine of the home network. When the answer is `heyarr_address_refused`, add the name in the address to `HEYARR_HOSTS` of HeyArr.
Heya calls HeyArr. HeyArr never calls Heya. HeyArr learns the number and the name of the account that asks.

## States

| State | Meaning |
| --- | --- |
| `asked` | Waits for a yes in HeyArr |
| `declined` | Somebody said no. Requesting it again asks anew. |
| `approved` | HeyArr looks for it |
| `loading` | A download is on its way |
| `in_library` | All that was requested is there |

Every two minutes Heya asks HeyArr what changed. When a title has arrived, Heya scans the libraries of its kind, so **Play** appears without waiting for the next scheduled scan.

In HeyArr, an account can be set to go without a yes.

## API

| Route | What it does |
| --- | --- |
| `GET /v1/requests` | Own requests. With `all=true`, an administrator gets those of everybody. `state` says whether HeyArr answers, and `allowed` whether the account may request. |
| `POST /v1/requests` | Requests a title: `{"kind":"movie","tmdb_id":603}`, `{"kind":"series","item_id":"…","seasons":[3]}` or `{"kind":"album","release_group":"…"}`. The same title again gives the same request. |
| `GET /v1/requests/search?q=` | Titles that this account does not have, by name. The words go through HeyArr to heya.media. Send the `record`, `tmdb_id` or `release_group` of a title back to request it. |
| `DELETE /v1/requests/{id}` | Takes a request back, until it is approved. An administrator can remove every request. No file is deleted. |
| `GET`, `PUT`, `DELETE /v1/admin/requests` | Reads, sets or removes the address and the key |

`absent_seasons` of `GET /v1/series/{id}/missing` names the seasons that a series lacks.

An account with an age limit can request only films and series that it would also be shown.
`request_unknown` means that nobody can find the title by this ID yet. `request_refused` gives the reason of HeyArr in `value`.

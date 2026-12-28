# notes

A small server for notes, kept in memory.

- `python3 server.py` serves on 127.0.0.1, port 18473 or the one in `PORT`.
- `POST /notes` with the text as the body adds a note and answers `201` with it as JSON.
- `GET /notes` answers with all notes as a JSON list, oldest first.
- `DELETE /notes/<id>` deletes one and answers `204`. An unknown id answers `404`.

`python3 check_live.py` checks a server that is already running, over one connection as a browser does.

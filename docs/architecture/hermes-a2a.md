# Hermes A2A links

How clud sets up two Hermes agents on two machines to talk over A2A, and how it
finds out why a link does not work (#3725). Code: `crates/clud-bin/src/hermes_link/`.

## What Hermes does (recorded on v1.1.2)

| Fact | Consequence |
| --- | --- |
| The agent card needs no authentication | A readable card proves reachability and identity, not access |
| A token not in the running gateway's settings gets 401 `-32050` | The caller cannot tell "not loaded yet" from "different token" |
| A known token whose name is not trusted gets 403 | A wrong name is never a 401 |
| A token without `name:` makes the gateway listen on loopback only | The peer gets no connection at all |
| Writing `.env` changes nothing until the gateway's next look (30 s) | A link tested at once fails although the files are right |
| `hermes config set` on an `A2A_*` key has the gateway apply its files and waits for it | No restart and no polling |
| `hermes config unset` does not | Removing a token needs a `config set` too, or the token works for up to 30 s more |
| `hermes gateway restart` without an installed service runs in the foreground | clud never restarts the gateway |
| `config.yaml` expands `${NAME}` from `.env` | A token is never a command argument |

## Who can tell what

`judge` takes what **both** machines saw: the callee asks its own gateway with the
token it was given, and the caller asks the callee.

| Callee, of itself | Caller, of the callee | Verdict |
| --- | --- | --- |
| no connection | any | `GatewayDown` |
| 401 | any | `TokenNotLoaded` |
| 403 | any | `PeerNameNotTrusted` |
| 200 | no connection | `Unreachable` |
| 200 | another agent's card | `WrongMachine` |
| 200 | 401 | `TokenDiffersBetweenSides` |
| 200 | 200 | `Ok` |

The request is `tasks/list`, which is authenticated and needs no model.

## What clud changes

`Local::add` edits Hermes' `.env` (found with `hermes config env-path`) and the
`a2a_agents.clud-<host>` entry of `config.yaml`:

- It adds the peer's token and name to `A2A_PEER_TOKENS` and `A2A_TRUSTED_PEERS`.
- It sets `A2A_PORT` if missing, because A2A is off without it, and opens a loopback
  listener to the network (`A2A_HOST=0.0.0.0`). Hermes then requires a token from
  everyone, including programs on the same machine.
- If there was no trust list, it writes one that names exactly the peers that
  were trusted before, so nobody is locked out or let in.

`Local::remove` takes back exactly those edits, keeps anything changed in
between, and has the gateway forget the token at once. A failed `add` does the same.

## Tests

`hermes_link/fake.rs` is a Hermes with the recorded behavior, so the tests run
without Hermes, a network or sleeps. When the supported Hermes changes, check the
first table again against the real one.

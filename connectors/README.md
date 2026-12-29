# Kiteframe connectors

Read-only provider readers that judge one goal condition of a persistent agent.
This package does not talk to Kiteframe yet. The connector host that lists and records
observations comes later (ticket 6, second half).

## GitHub reader

```python
async with GitHubReader(token) as reader:
    observation = await reader.observe("owner/repo", 7, "github.required_checks.v1")
```

`observe` returns a verdict (`satisfied` or `unsatisfied`), small JSON `facts`, and
`source_digest`: the lowercase SHA-256 of the canonical JSON of every response body it read,
in order. If a read fails, the digest covers the bodies read before the failure.

| Evidence type | Satisfied when |
|---|---|
| `github.unresolved_reviews.v1` | No review thread is unresolved, and no reviewer's latest deciding review (approve, request changes or dismissed; comments don't count) requests changes |
| `github.required_checks.v1` | Every check required on the base branch, by branch protection or by a ruleset, passed on the head commit. A check passes when every result with its name is a completed check run with `success`, `neutral` or `skipped`, or a `success` commit status. A required check with no result has not passed. A required check tied to an app (`app_id` or `integration_id`) only counts check runs from that app |
| `github.pull_request_state.v1` | The pull request is merged |

The reader never guesses `satisfied`. A missing page, HTTP error, rate limit, missing
permission, malformed body, or a count that doesn't match the items read gives `unsatisfied`
with `complete: false` and a `reason`. A base branch with no required checks gives
`satisfied` with `required: 0`. A protected branch whose required checks the token cannot see
gives `unsatisfied` with reason `required_checks_unreadable`.

Facts hold counts, states, commit SHAs, branch names and reviewer logins (at most 20 names).
They never hold comment text, the token or a raw response.

The reader talks to `api.github.com` only, not GitHub Enterprise Server. It sends only `GET` requests and one GraphQL `query`. Its transport refuses every
other request before it leaves the process.

## Permissions

| Request | Fine-grained token | GitHub App token |
|---|---|---|
| `GET /repos/{o}/{r}/pulls/{n}` | Pull requests: read | Pull requests: read |
| `GET /repos/{o}/{r}/pulls/{n}/reviews` | Pull requests: read | Pull requests: read |
| GraphQL `pullRequest.reviewThreads` | Pull requests: read (inferred) | Pull requests: read (inferred) |
| `GET /repos/{o}/{r}/branches/{branch}` | Contents: read | Contents: read |
| `GET /repos/{o}/{r}/rules/branches/{branch}` | Metadata: read | Metadata: read |
| `GET /repos/{o}/{r}/commits/{sha}/check-runs` | Not listed by GitHub | Checks: read |
| `GET /repos/{o}/{r}/commits/{sha}/status` | Commit statuses: read | Commit statuses: read |

Sources: GitHub's pages "Permissions required for fine-grained personal access tokens" and
"Permissions required for GitHub Apps". Those pages don't list GraphQL fields, so the GraphQL
row is inferred. The fine-grained token page has no check-runs entry, so
`github.required_checks.v1` may need a GitHub App token, or a classic token with `repo` scope
for a private repository (from the check-runs page). Grant no write permission.

## Status

The tests use hand-written responses and never reach the network. Behaviour against the
live GitHub API is unproven, in particular what `GET /branches/{branch}` returns to a token
that cannot read branch protection. CI's `connectors` job and the ship verification script run
these three checks.

```sh
uv run ruff check .
uv run pyright
uv run pytest -q
```

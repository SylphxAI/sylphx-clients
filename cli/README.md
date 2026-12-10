# sylphx CLI

Every Sylphx API method as a command, generated from the one schema, plus a
small hand-written porcelain on the generated Rust SDK.

```sh
curl -fsSL https://github.com/SylphxAI/sylphx-clients/releases/latest/download/install.sh | sh   # or: npm i -g @sylphx/cli · cargo install sylphx-cli
sylphx login                          # approve selected orgs at sylphx.com/device; one role-scoped key per org
                                      #   keys go to the OS keychain, with graceful 0600 file fallback on headless hosts
sylphx login --api-key -              # agents and CI: an Access key on stdin (or SYLPHX_API_KEY)
sylphx init --unclaimed               # agents: bootstrap a temporary unclaimed project with zero prior credentials
sylphx token --scope hosting:deploy   # one short-lived token (15 min) for one scope, on stdout only
sylphx org use acme                   # active org when no --org, resource name, or linked context selects another
sylphx whoami --org beta              # verify beta's stored credential against the API (--offline for local metadata)
sylphx logout                         # forget selected credentials; supplied API keys are not revoked
sylphx logout --all                   # forget all stored credentials; add --revoke to revoke supplied keys
sylphx auth status                   # first use discovers/provisions the default project and production environment
sylphx link --env orgs/…/envs/…       # optional advanced target override for this directory
sylphx data databases create main --spec.compute-units 2
sylphx data databases list -o json
sylphx up                             # deploy the linked checkout (or pass --wait to follow until live)
sylphx deploy                         # a Release of this checkout's HEAD, followed until live (exit 0) or failed (exit 1, reason)
sylphx logs                           # stream runtime logs (or pass --build to follow the latest build attempt)
sylphx env ls                         # list environment secret keys (and manage values with set/get/rm/pull)
sylphx status                         # the linked environment's live Release: per-service artifact digest and source SHA
sylphx rollback                       # the previous served artifacts, without a build (docs/services/hosting/releases.md)
sylphx events listen --forward localhost:3000/hook   # a topic's events, signed like a webhook, to a local URL
sylphx data docs search --index docs rate limits    # Markdown docs in a search index: path:line hits
sylphx mcp                            # the MCP server over stdio
sylphx mcp setup                      # register it with Claude Code, Codex, Cursor, VS Code, …
```

Internal build-machine execution (`build run|image|cache|source`) and Android device-farm workflows (`devices run`) live in `sylphx-operator` (`tools/operator`).

- Login needs no organization up front: select one, several, or all memberships
  in the browser. `sylphx login --org acme` locks approval to that organization.
  The CLI stores every issued key separately; there is no cross-tenant key.
  Commands choose credentials by `--org` (slug, id, or `orgs/{id}`), a full
  resource name, `SYLPHX_ENVIRONMENT` / the nearest project link, then the active
  org set by `sylphx org use <slug>`. Switching active org does not rewrite a
  checkout's link; specify the project/environment when working in another org.
  `--key` / `--api-key` and `SYLPHX_API_KEY` still override stored credentials.
  Existing single-key credentials files and keychain entries remain readable.
  Re-login merges approved org credentials without deleting other orgs;
  `logout --org <slug>` removes just that org, while `logout --all` removes all.
  API-key sessions (supplied login keys or process overrides) log out locally only.
  Pass `logout --revoke` to revoke the supplied key server-side too; this can break
  other clients sharing it. A process override revokes only that process key, never
  unrelated stored keys, even with `--all`. Without an override, `--revoke` targets
  the selected stored credential (`--all`: every stored credential).

  Device logins stored by this version record their origin and retain automatic
  server-side revocation on logout. Older/imported org entries have no reliable
  origin marker: logout removes them locally unless `--revoke` is explicit. To
  restore automatic revocation, sign in again through the browser. From a device
  session, `--all` automatically revokes only marked device credentials; unmarked
  entries are removed locally. Logout also clears the local token cache. Changing
  an environment variable is outside the CLI: unset `SYLPHX_API_KEY` separately.
- `sylphx <service> <collection> <verb> [NAME|PARENT|ID] [--flags]`: flags
  are the spec fields in dotted kebab-case (`--spec.compute-units`);
  `--from-file` takes a whole request; `--output table|json|yaml|name`.
- First use follows the Vercel/Railway project-discovery pattern. After sign-in,
  an environment-scoped command (including `auth status`) discovers the
  selected org's `default` project and its `production` environment. When
  there is no standard target, a single existing target is reused; an empty
  collection is provisioned through public Access. Creation uses stable
  idempotency keys, and a concurrent slug conflict is rediscovered.
  The resolved full names are kept in `.sylphx/project.json`; reruns reuse them.
  Automatic persistence is best-effort: if the destination cannot be written,
  the command warns and uses the resolved context in memory; subsequent runs
  rediscover it. An explicit `sylphx link` still fails if it cannot write the link.
  Build's project-scoped commands bootstrap the project the same way.
  Sylphx's own projects use this same public path, with no tenant special case.
- Multiple existing projects/environments without a standard default require
  a choice: the error lists their full names. Select one with
  `sylphx link --project web --env production`, or pass an explicit full name.
  Discovery never crosses the selected org/project, and `--org` does not
  overwrite a checkout's link to another organization.
- Linking follows [Vercel project linking](https://vercel.com/docs/cli/link):
  an explicit target is authoritative, not a hint. `link --env` accepts a full
  environment name without `--project`; a slug or environment id uses the
  selected project. `--project` accepts a slug, id, or exact project name.
  Conflicting parents and malformed names fail before the link is written.
  Without target flags, linking reuses `SYLPHX_ENVIRONMENT`, then the nearest
  link in the selected organization, then the credential scope and public
  discovery above. Changing project clears the old environment; changing only
  environment retains the selected project. No list-order choice is made.
  A successful link writes all three full names (`org`, `project`, `env`) to
  `.sylphx/project.json`; an incomplete selection is never reported as success.
  Explicit linking intentionally persists the selected process context; other
  commands never persist a process-only override. Build reads this same context
  and leaves machine shape, region, grants, and admission to the public platform.
- A bare id (`main`) expands below the resolved environment. Explicit resource
  names and `--env` remain advanced overrides; `SYLPHX_ENVIRONMENT=orgs/…/projects/…/envs/…`
  overrides the nearest link for that process; only an explicit `link` persists it. A link
  in another shape (such as `{orgId, projectId}`) is skipped with a warning.
- Mutations wait for their Operation (`--no-wait` to skip); `--dry-run` sets
  `validate_only`; updates send the etag they read and a mask of the flags
  given; destructive calls ask first (`--yes` to skip).
  A masked update requires resource fields only within the selected paths;
  fields outside the mask are left unchanged. Creates, unmasked replacement
  updates, and wildcard masks retain the full required-field checks.
- `sylphx apply` reads `sylphx.toml` (or `--manifest PATH`, including a Release's
  `declarations.json`) and uses the shared Resource planner and writer.
  `--offline` checks Resource declarations and, for TOML manifests, service
  `env_isolation` without a key or network. This is not full deployment
  validation. JSON inputs are Resource declarations only. `--dry-run` plans
  Resource changes without writing; `-o json` prints the Resource actions and
  unsettled names.
  `--detailed-exitcode` returns 0 for no changes, 2 for changes, and 1 for
  errors. `--timeout SECONDS` defaults to 600 per Resource. `--release ID`
  and `--source REPO@SHA:PATH` record provenance; a Release run also writes
  its compact JSON result to `/dev/termination-log`. `--force` allows a
  standalone run to write a Resource managed by a Release. Eligible kinds
  are listed in `clients/apply/declarable.toml`; this list remains empty
  until each kind's writer cutover is complete.
- `sylphx api GET /v1/whoami` is the raw escape hatch.
- `sylphx data docs sync|search|read` keeps a Markdown tree in one of the
  environment's search indexes. `sync [GLOB…] --index ID --revision REV`
  (run it on each merge) writes one document per `#` to `###` section with
  its path, heading and line numbers, then deletes the documents it wrote for
  that source at any other revision (nothing else in the index); a run matching no file is refused. `search QUERY` prints the
  best sections as `path:line` with the matching line; `read PATH[:LINE]
  [--lines A-B]` prints a file or a range of it. `--index` and `--source`
  default to `SYLPHX_DOCS_INDEX` and `SYLPHX_DOCS_SOURCE`, which also give
  `sylphx mcp` its `docs_search` and `docs_read` tools.
- `sylphx events listen [TOPIC] --forward URL` relays a topic (default: the
  environment's whole bus) to a local URL while you develop. It creates a
  temporary Queue and a Subscription of the topic into it, long-polls the
  Queue, and POSTs each event as the CloudEvent JSON body a webhook endpoint
  receives, with `webhook-id`, `webhook-timestamp` and `webhook-signature`
  (Standard Webhooks) under the `whsec_…` secret printed at start: `--secret`,
  else `SYLPHX_LISTEN_SECRET`, else one generated once and kept in the config
  directory (`listen-secret`, 0600). An event the receiver answers is acked
  and printed with its status; one it cannot reach is tried again after 3 s.
  `--types` and `--sources` filter; `--count N` exits after N events; `-o
  json` prints one JSON line per event. Ctrl-C deletes the Queue and the
  Subscription.
- Internal build-machine (`build run|image|cache|source`) and Android
  device-farm (`devices run`) operator workflows live in `tools/operator`
  (`sylphx-operator`).

## Deploy from self-hosted GitLab

Register the GitLab project by its numeric project ID. Use a public HTTPS
instance base (include the installation subpath, if any). Create two separate
Secrets and use their full, numbered SecretVersion names below: one for the
GitLab API/repository credential and one for the webhook token. The CLI takes
only version references here, not the token values.

```sh
# API_TOKEN_VERSION and WEBHOOK_TOKEN_VERSION hold SecretVersion names.
sylphx connections create gitlab-example \
  --spec.gitlab.instance-url https://gitlab.example.com \
  --spec.gitlab.project-id 4321 \
  --spec.gitlab.api-token-version "$API_TOKEN_VERSION" \
  --spec.gitlab.webhook-token-version "$WEBHOOK_TOKEN_VERSION"
sylphx hosting gitlab bind gitlab-example --branch main
sylphx hosting gitlab status -o json
```

The Hosting commands target the environment selected by `sylphx link`,
`SYLPHX_ENVIRONMENT`, or an explicit `--env` full name. Once `status` reports a
non-null `gitlabBindingId`, configure a GitLab project Push events webhook at
`https://api.sylphx.com/v1/webhooks/gitlab?connection=<gitlabBindingId>` using
the same webhook token stored in Secrets. A null binding ID means there is no
verified webhook binding yet. To detach the source from the environment
without removing the Connection or Secrets, run `sylphx hosting gitlab unbind`
(add `--yes` in scripts).

## `sylphx token --scope <scope>`

Prints one token and a newline on stdout, for tools that need a credential for
a single scope (cargo, deploy scripts). Everything else goes to stderr; the
exit code is non-zero, with a one-line reason, when you are not signed in, the
login may not grant the scope, or the scope is not registered.

- The token is a child Access key in your login's own org/project/env, with
  only that scope and a 15 minute life (label `token:<scope>`). Your login
  key is never printed. Scopes are the registered ones (`packages:read`,
  `packages:publish`, `hosting:deploy`, `ai:inference`, ...); an unregistered scope is refused.
- It is cached in `<config dir>/token-cache/` (mode 0600) per login and
  scope, and reused until 2 minutes before it expires, so a cargo build mints
  one key, not one per crate. `sylphx logout` clears the cache.
- With `SYLPHX_API_KEY` (CI) it mints from that key the same way. A key that
  may not mint keys is printed as-is only when it carries the scope and
  expires within 60 minutes (the key a GitHub Actions OIDC exchange issues);
  otherwise the command refuses.
- A login that may not grant the scope is refused; a per-scope step-up device
  login needs server support that is not there yet.

```toml
# .cargo/config.toml
[registries.example]
credential-provider = ["cargo:token-from-stdout", "sylphx", "token", "--scope", "packages:read"]
```

Use `--scope packages:publish` for publishing. Neither is covered by the
`*:read` / `*:write` wildcards, so a login must hold them by name.

`generated/commands.json` is `sylphx-gen` output; never edit it.

## Container image

`clients/cli/Dockerfile` builds the CLI into a distroless image (no shell,
CA certificates, uid 65532, writable `/tmp`); the Release v2 apply Job runs
`sylphx apply ...` from it inside tenant environments. The build context is
the repository root: `docker build -f clients/cli/Dockerfile .`.

`.github/workflows/cli-image.yml` publishes it on every push to `main` that
changes anything under `clients/`, as `registry.sylphx.com/library/sylphx-cli:<commit sha>`, and
prints the digest reference in the run summary. Tenant namespaces pull it with
the platform `registry-pull-secret`.

The release controller pins the image by digest through one environment
variable, set in `SylphxAI/infra` (`infra/addons/release-controller`, the
controller Deployment's `env`):

```yaml
- name: SYLPHX_APPLY_CLI_IMAGE
  value: registry.sylphx.com/library/sylphx-cli@sha256:<digest from the run summary>
```

## Lease request files

`--from-file` contains the **whole method request**, not just the HTTP body.
Lease request field names are checked against the schema before defaults or API
calls. Unknown or misplaced fields fail with `UNKNOWN_FIELD` and the dotted
field path; caller-owned map keys remain open.

For example, create an Android lease lasting 1800 seconds:

```json
{
  "parent": "orgs/ORG/projects/PROJECT/envs/ENV",
  "lease": {
    "spec": {
      "kind": "android",
      "image": "template:android",
      "shape": "linux-l",
      "ttl": "1800s"
    }
  }
}
```

Run `sylphx sandboxes leases create --from-file android.json --output json`.
A top-level `spec` in this file is invalid: the path is `lease.spec`. The
server's REST body for `POST /v1/{parent}/leases` is the Lease itself, so its
body uses a top-level `spec` instead. Do not interchange the two documents.
After creation the CLI prints the server-resolved kind, image, size and TTL
on stderr; stdout retains the selected output format.

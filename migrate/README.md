# Migration history cutover

Stop the legacy migrator before running `sylphx migrate apply`. The native
runner imports receipts for verified historical files without replaying them.
Use `sylphx migrate status` to check the applied and pending sets first.
A native ledger left empty by an unsuccessful first attempt does not block
verified import. If any native receipt exists, the runner refuses conflicting
or newly discovered legacy revisions.

## Migration directories on Kubernetes

Both `sylphx migrate` and `sylphx-migrate platform` require regular `.sql`
files directly in the migration directory. Do not pass a ConfigMap volume
root: Kubernetes exposes its keys there as symlinks through `..data`. Resolving
each key on demand can mix generations if the projection changes during a read.

Prefer putting versioned SQL in the digest-pinned migration image. If SQL must
come from a ConfigMap, use an immutable, versioned ConfigMap. Resolve `..data`
once, verify its generation directory is inside the mounted volume, and copy
only the expected regular SQL files from that generation (never follow file
symlinks) into a private `emptyDir`. Verify filenames and expected content hashes
before running the migrator against that directory. A missing file, unexpected
file, or hash mismatch must stop the Job before it applies anything.

## Closed desk reports

The static SQL checker accepts a fresh, zero-argument JSONB report in
the reserved desk_report schema when it is a single SQL SELECT declared STABLE or IMMUTABLE with
search_path fixed to pg_catalog, pg_temp and the next statement revokes PUBLIC
EXECUTE on that exact signature. The migration applies the pair atomically.
This changes lint admission only: it does not grant schema CREATE, change
function ownership, or publish a reader credential. Use the existing
aggregate-reader policy to register and verify a tenant-owned report.

- **Drizzle:** Keep the original SQL bytes and give the files increasing
  native IDs in Drizzle journal order. The runner verifies the SHA-256 of each
  file against `drizzle.__drizzle_migrations`. The history must be an exact
  prefix of the native migration directory. The migrator needs read access to
  that ledger (not write access).
- **Atlas `--baseline`:** Keep the complete Atlas source through the named
  revision. A subsequent executed Atlas revision authenticates the skipped
  prefix using its existing cumulative hash. If there is no such revision
  or independent receipt, add `"atlas_baseline": true` to each covered
  entry in the legacy lint baseline JSON. Each entry must pin the exact
  `file` and `sha256` of the archived cutover source, list all `findings`
  (empty is valid), and include a nonblank `justification`. Pass the file
  with `--legacy-lint-baseline`. A checksum pin alone does not skip SQL on an
  empty database; the Atlas receipt must exist on the target. The original
  Drizzle ledger is archival after an explicit Atlas baseline cutover.

## Explicit table privileges

The safety linter admits static PostgreSQL grants of SELECT, INSERT, UPDATE,
DELETE, and REFERENCES on named tables to one named role. SELECT, INSERT,
UPDATE, and REFERENCES may name individual columns. For example:

    GRANT SELECT, UPDATE (body, version) ON TABLE public.items TO app_runtime;

The role must already exist and the migrator must hold the necessary grant
rights. Grants do not replace row-level-security policies or the ENABLE and
FORCE ROW LEVEL SECURITY requirements for new tenant tables. PUBLIC, wildcard
object sets, role membership, delegation, and dynamic SQL remain refused.

## Explicit runtime ACLs

Use the native command with `--explicit-runtime-acl` when runtime roles must
not share object privileges. The Release planner still verifies and seals
attached runtime logins, but the runner does not synthesize table, sequence or
routine grants, including on an empty redeploy. Define object privileges in
schema migrations. This mode does not remove previously granted ACLs; review
and reconcile existing ACLs before switching an already deployed database.

    REVOKE ALL ON FUNCTION app.lookup(uuid) FROM PUBLIC;
    GRANT EXECUTE ON FUNCTION app.lookup(uuid) TO app_reader;

The native writer checks the exact overload, ownership, SECURITY INVOKER mode,
absence of PUBLIC EXECUTE and authorized runtime recipient in the migration
transaction. The external data-migrate adapter cannot execute these guarded
statements. Use a CLI build that understands the flag in the Release Job.

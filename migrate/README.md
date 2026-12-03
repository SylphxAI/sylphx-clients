# Migration history cutover

Stop the legacy migrator before running `sylphx migrate apply`. The native
runner imports receipts for verified historical files without replaying them.
Use `sylphx migrate status` to check the applied and pending sets first.
A native ledger left empty by an unsuccessful first attempt does not block
verified import. If any native receipt exists, the runner refuses conflicting
or newly discovered legacy revisions.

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

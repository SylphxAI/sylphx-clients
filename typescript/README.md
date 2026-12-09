# @sylphx/sdk

The Sylphx SDK for TypeScript and JavaScript: one API
(`https://api.sylphx.com`), one key, one namespace per service. Zero runtime
dependencies for the API client (`fetch` only); runs on Node 20+, Bun, Deno, workers, and
browsers (browsers with publishable keys only).

```sh
npm install @sylphx/sdk
```

```ts
import { createSylphx } from '@sylphx/sdk'

const sylphx = createSylphx({
	apiKey: process.env.SYLPHX_API_KEY,
	env: 'orgs/acme/projects/web/envs/production',
})

// 8 unified pillars: compute, data, security, flow, comms, observe, ai, money
const { rows } = await sylphx.data.sql.query('SELECT id, email FROM users WHERE active = $1', [true])
await sylphx.comms.emails.send({
	from: 'Acme <no-reply@acme.dev>',
	to: 'ada@acme.dev',
	subject: 'Welcome',
	html: '<p>Ready.</p>',
})

// Code-first durable workflows (`sylphx.flow.defineWorkflow`)
export const onboarding = sylphx.flow.defineWorkflow('onboarding', async (ctx, step) => {
	const user = await step.run('load-user', async () => rows[0])
	await step.sleep('cool-off', '1h')
	const approval = await step.waitForHuman('manager-approval', { timeout: '7d' })
	return { user, approved: approval.approved }
})
```

The lower-level `new Sylphx()` client remains available and exposes every individual service namespace (`sylphx.data`, `sylphx.hosting`, `sylphx.observability`, …) plus `sylphx.compute`, `sylphx.security`, `sylphx.flow`, `sylphx.comms`, `sylphx.observe`, and `sylphx.pillars`:

```ts
import { Sylphx } from '@sylphx/sdk'

const sylphx = new Sylphx() // reads SYLPHX_API_KEY (and SYLPHX_BASE_URL)
const me = await sylphx.access.whoami({})
for await (const project of sylphx.access.projects.listAll({ parent: me.org })) {
	console.log(project.name)
}
```

- Every service is a namespace (`sylphx.data`, `sylphx.hosting`, …) and every
  collection an object on it (`sylphx.data.databases`), with `get`, `list`,
  `listAll`, `create`, `update`, `delete`, and each custom method.
- Types are camelCase; the wire is snake_case JSON, converted by a generated
  codec.
- Mutations of reconciled Resources return an `Operation`; `await op.wait()`
  resolves to the settled Resource.
- Errors are `SylphxError` (`code`, `status`, `retryable`, `effect`, `detail`,
  `requestId`) from the one RFC 9457 problem body.
- Retryable answers are retried with full-jitter backoff, honouring
  `Retry-After`; each logical mutation sends one `Idempotency-Key`.
- `sylphx.invoke('data.databases.get', { name })` calls any method by id with
  wire JSON.
- In a browser, use the environment's publishable key
  (`SYLPHX_PUBLISHABLE_KEY`, delivered by the platform to every service and
  safe to ship in a bundle). It calls only browser-safe methods, such as error
  capture:

  ```ts
  const sylphx = new Sylphx({ apiKey: PUBLISHABLE_KEY }) // e.g. from a public build-time variable
  window.addEventListener('error', (e) =>
  	sylphx.observability.errorGroups.capture({
  		parent: 'orgs/-/projects/-/envs/-',
  		errorEvent: { exceptionType: e.error?.name ?? 'Error', message: e.message, stack: e.error?.stack, release: RELEASE },
  	}),
  )
  ```
- Data-plane calls use the same platform API and key: Sylphx Data's objects, key-value entries, and search documents are
  `sylphx.data.objects`, `sylphx.data.kv` (strings and counters, plus
  `getMany`, hashes, lists, sorted sets, `scan`, and `expire`),
  `sylphx.data.documents`, and `sylphx.data.search` (at
  `https://api.sylphx.com`). Every such call
  carries one `Sylphx-Effect-Id`, reused on its retries, so a retried write is
  applied once.
- `SYLPHX_URL` and `SYLPHX_SECRET_URL` (per-project `<project>.api.sylphx.com`
  hosts, retired on 2026-09-03) are not read; a base URL on such a host is
  ignored with a warning.
- Per-service subpath imports tree-shake: `import { DataApi } from '@sylphx/sdk/data'`.

```ts
// Bytes travel base64 (`body`, `value`, `documentJson`); the bucket, namespace,
// and index are Data Resources of the environment (`sylphx.data.buckets`,
// `sylphx.data.kvNamespaces`, `sylphx.data.searchIndexes`).
await sylphx.data.objects.put({ bucketId: 'uploads', key: `${orgId}/cv.pdf`, body: base64, contentType: 'application/pdf' })
const { body } = await sylphx.data.objects.get({ bucketId: 'uploads', key: `${orgId}/cv.pdf` })
const hits = await sylphx.data.kv.increment({ namespaceId: 'ratelimit', key: `ip:${ip}` })
await sylphx.data.kv.zsetAdd({ namespaceId: 'board', key: 'weekly', members: [{ member: userId, score: 120 }] })
const { score } = await sylphx.data.kv.zsetScore({ namespaceId: 'board', key: 'weekly', member: userId })
await sylphx.data.documents.put({ indexId: 'articles', documentId: slug, documentJson: btoa(JSON.stringify(article)) })
const { hits: found } = await sylphx.data.search.query({ indexId: 'articles', query: 'pricing', limit: 10 })
```

### Consent and checkout attribution

Use `@sylphx/sdk/signal` for browser consent, campaign capture and the Events
checkout binding. The subpath has no runtime dependencies and can also be
imported on the server.

Browser measurement defaults to your page's HTTPS origin. Serve or forward
`POST /v1/analytics/events:batch` (events and aliases) and
`POST /v1/events/attribution_bindings` (checkout and signup) on that origin.
Forward these exact routes to the measurement API from your server; preserve
response status, publishable key, request body (including gzip), and original
privacy signals. Do not redirect the browser or forward application cookies.
To use a separate first-party measurement origin, set `ingest.baseUrl` to its
HTTPS origin and configure CORS and CSP for that origin. The browser checkout
helper uses the configured ingest origin unless explicitly overridden.
Server-side `bindCheckoutAttribution` and `captureSignalAlias` callers must pass
a trusted, explicit HTTPS `baseUrl`.

```ts
import { createSignalBrowser } from '@sylphx/sdk/signal'

const signal = createSignalBrowser({
  // Optional trusted country code; otherwise try same-origin /cdn-cgi/trace.
  region: country,
  // Pass true if the original document request carried Sec-GPC: 1.
  gpc: serverSawGpc,
  getMetaConsent: () => consentManager.currentMetaChoice(), // optional current opt-in/refusal
})
await signal.ready
// Use signal.getConsent() in your UI. Only call setConsent from a real choice.
// Supported choices: 'granted', 'analytics_only', 'denied'.
await signal.bindCheckoutAttribution({ checkoutSessionId }, {
  apiKey: publishableKey,
  pageLocation: new URL('https://example.com/landing'), // optional public path
})
```

EU/EEA/UK/CH/KR and unknown regions deny collection by default. Known opt-out
regions grant all four Consent Mode flags unless the user chooses otherwise.
Capture starts only once the region or stored choice authorizes it. Regional
defaults can allow the Google click IDs `gclid`, `gbraid`, and `wbraid`, but
Meta identifiers require an affirmative current Meta choice.
Choose `analytics_only` to grant analytics storage while denying all three
ad flags. Checkout can send GA4 identifiers and an optional public page URL
with allowlisted UTMs, but no ad click or browser identifiers.
The same `resolveEffectiveConsent({ region, storedChoice, gpc })` policy applies
to the browser and at checkout. Global Privacy Control always wins. Call `capture()` on SPA navigation and `dispose()` when tearing down the
client. Consented campaign data expires after 30 days; opting out clears the
SDK's campaign storage. A trace failure is not evidence of an opt-out region.

Set `requireExplicitConsent: true` to require an explicit grant in every region.
Signal honors a stored grant or a call to `setConsent('granted')` or
`setConsent('analytics_only')`. The browser skips the region lookup and doesn't
collect or buffer campaign data or page paths before grant. `capture()` returns
`undefined` while analytics consent is denied. GPC still overrides a grant. If
you bind checkout on the server too, omit the region hint there to apply the
same opt-in policy.

With `ingest` configured, `pageView(path?, properties?, options?)` sends one view
per route navigation. Pass `{ eventId: 'pv_pricing_1' }` as the third argument and
reuse that ID for the same logical view across retries or remounts. Otherwise,
Signal generates a UUID. Caller properties and IDs are never buffered before
consent.

When analytics storage is granted, including by regional default, Signal saves a
random anonymous ID in first-party `localStorage` on the first send. It is shared
across reloads and tabs on the same origin and replaced after 13 months. The
session ID lives in `sessionStorage`: it survives reloads and SPA navigation in
the same tab and changes when more than 30 minutes have passed since the last
send. If the browser blocks identity storage, the IDs stay in memory. Signal
uses no cookies or fingerprinting for identity.

Use `identify(opaqueId)` for signed-in events; the supplied ID stays in memory.
Call `reset()` on logout to clear both stored IDs without changing consent.
Withdrawing analytics consent also clears both IDs and stops sends. Clearing
browser storage does not erase events already received. Anonymous counts from
older SDK versions counted full page loads rather than returning browsers, and
historical events are not relinked.

With `ingest.linkAnonymousForErasure: true`, the browser checkout helper can
reuse an existing acknowledged anonymous ID and its SHA-256 commitment, plus
its current SDK-managed session ID if available. Use the same API origin and
publishable key for ingestion and binding. This requires effective analytics
consent and no GPC. The helper never sends the raw proof, creates an identity,
or sends a beacon. Explicit checkout IDs keep their legacy behavior without
inheriting the SDK's commitment.

For Google Consent Mode v2, pass `google: { mode: 'basic' | 'advanced', gtag,
load }` to `createSignalBrowser`. Supply an adapter that forwards
`gtag(command, flags)` to the Google tag as `gtag('consent', command, flags).` Let the SDK call
`load` to initialize the tag *after* it queues the default flags; don't load or
configure the tag separately. Basic (default) waits for grant. Advanced allows
Google's denied-state cookieless pings before an explicit choice in a known
region unless explicit-consent mode is on. It does not start the tag on GPC or
explicit opt-out. Consent Mode updates a tag already loaded on the page; it
does not unload it, clear cookies set by third parties, or guarantee zero
network requests after withdrawal.

Pass `meta_capi: 'granted'` or `'denied'` in the browser binding options to
forward the site's explicit Meta Conversions API choice. On the server, import
`bindCheckoutAttribution` directly and pass the original browser request's
`headers` plus `privacy: { region, storedChoice, meta_capi }` from trusted
region and persisted-choice sources. Omit `meta_capi` when there is no
separate destination choice. For withdrawal, send `'denied'`, not omission.
A Meta grant cannot override denied ad consent, and a checkout with an
acknowledged Meta denial stays denied on retries. GPC is forwarded and
always denies ads and Meta CAPI. Use a single writer and await the binding
before redirecting to payment; do not retry an old consent snapshot after
it changes.

The Events endpoint preserves existing attribution fields on sparse upserts.
Denied requests send checkout identity and the denied consent flags only, so
settled purchase delivery is suppressed; this is not a backend erasure API.
Google click IDs map to their typed fields and a consented Meta click can supply
`fbc`. Each click ID carries `firstSeenAt` (Unix milliseconds) from the URL that
first showed it, sent as `<id>_first_seen_at`. A click ID without one, or first
seen more than `clickIdMaxAgeMs` ago (default 90 days, on `createSignalBrowser`
or `bindCheckoutAttribution`), is dropped on read and never sent. When you pass
`attribution` yourself, include the original observation time. Server callers'
`headers` also supply the buyer's `User-Agent`. Set `gaMeasurementId` to normalize the matching GA4 session cookie into
`ga_session_id`; unrelated or unrecognized cookies are ignored. UTMs are allowlisted and appended only to an optional public
`pageLocation`; the endpoint has no standalone UTM fields. The SDK strips the
input's query and fragment but cannot know if a path contains personal data:
only pass a public landing path.

Set `projectAttribution` on `createSignalBrowser` to keep only selected campaign
fields, including in page-view URLs. Return unchanged fields and omit the rest.
This does not change consent or checkout cookie eligibility.

### Upload and download bytes without base64 glue

Use the object helpers for in-memory files and buffers. They use the same
Data API and credentials as `data.objects.put` and `.get`; the server's object
limits still apply. For large browser uploads to S3, see the separate
[browser upload helper](#browser-file-uploads).

```ts
import { getObjectBytes, putObjectBytes } from '@sylphx/sdk/data/objects'

const target = { bucketId: 'uploads', key: 'profile/photo.png' }
await putObjectBytes(sylphx.data.objects, { ...target, body: file }) // Blob or Uint8Array
const { object, body } = await getObjectBytes(sylphx.data.objects, target) // body: Uint8Array
```

A Blob's media type is used unless you pass `contentType` explicitly. Pass
`expectedVersion` on uploads to require a specific current version or
`version` on downloads to read a particular version.

### Object upload transport and older SDKs

`data.objects.put` sends base64 bytes in an authenticated JSON request. Its
HTTP Content-Type is `application/json`; the object's MIME is the JSON
`contentType` field. It does not mint or PUT to presigned multipart URLs.

The older `@sylphx/sdk@0.27.0` exported `storage.uploads.create` and sent
Blob slices to presigned part URLs. That API is absent from this generated
SDK: upgrading such a caller requires migrating its upload and file-management
calls to Data's object API, not only changing its package pin. The old
`@sylphx/sdk/react`, `/server`, and `/nextjs` integrations are not equivalent
exports of this package either.

API modules are generated from the Sylphx schema registry by `sylphx-gen`;
handwritten runtime and sign-in modules are emitted from its templates. Do not
edit generated `src/` files by hand. Source: `clients/typescript` in the Sylphx monorepo,
published from its MIT mirror.

## The shared sign-in form (React)

```tsx
'use client'
import { ContinueSignInForm } from '@sylphx/sdk/sign-in'
import '@sylphx/sdk/sign-in.css'

export function SignIn() {
  return <ContinueSignInForm
    productName="Example"
    next="/app"
    termsUrl="/terms"
    privacyUrl="/privacy"
    endpoints={{ begin: '/auth/begin', verify: '/auth/verify' }}
  />
}
```

This optional entry needs React 18 or later; the API client does not import React.
Use the shared form rather than copying its markup. The same source renders the
hosted Account Portal: one email field, a six-digit code with paste/autofill and
automatic submission, a 30-second resend pause, and server-requested MFA. New and
returning accounts follow the same code path. Existing-password sign-in remains
a secondary action when the server reports it. No new password is requested.

Endpoints are **same-origin backend adapters**, not direct Auth URLs. `begin`
accepts `{email,next,method?}` and returns `{step:"email_otp",flow?,expires_in?}`
or `{step:"password"}`; the latter selects the email fallback before displaying
the code screen. `verify` (and optional `password`) accepts
`{email,flow,code,password,method,next,factor_proofs}` and returns `{next}` only
after the backend has established the session in an HttpOnly cookie. A 401
`{"error":"mfa_required"}` requests a TOTP/recovery proof without consuming the
primary code. Other upstream error details are never displayed. A 429 honors
`Retry-After`. Bind the pending flow and return path on the server, validate
Origin and expiry, and keep credentials, tickets and session tokens out of
browser storage and URLs. The final return path must be local.

Optional provider links (`providers: [{id,name,href}]`) come from the instance's
configuration. The form shows three, orders Apple first on iOS/Google elsewhere,
hides Google in known embedded browsers, and remembers only the last-used method.
Optional `passkeyBegin`/`passkeyFinish` enable conditional autofill and an explicit
passkey button. `registerBegin`/`registerFinish` enable the post-authentication
passkey offer, suppressed for 30 days after decline. The adapter owns the stable
RP ID, allowed origin, challenge and session. **Keep an existing product's RP ID
when adopting the component**; changing it strands existing credentials.

## Typed flags with offline defaults

```ts
const flags = sylphx.flags({
	parent: 'orgs/my-org/projects/my-project/envs/production',
	context: { userId: 'alice' },
})
const enabled = await flags.bool('new-checkout', false)
const layout = await flags.string('layout', 'classic')
const limit = await flags.number('limit', 10)
const settings = await flags.json('settings', { color: 'blue' })
```

Keep the handle for that environment and subject. It uses the existing Config
flags evaluator (remote by default, with a five-minute cache). If the API is
unreachable, it returns the last evaluated values held in memory, then the
call-site default when none exist. Missing flags and scalar type mismatches
also return the default. A new handle has no offline cache; create a separate
handle when changing environment or subject. OpenFeature providers are unchanged.

## Browser sign-in: `createAuthClient`

A small client for Sylphx Auth's client API (`/v1/client/*`) in a browser app.
It holds only a publishable key (`sylphx_pk_...`, public by design); a secret
key given to it throws.

```ts
import { createAuthClient } from '@sylphx/sdk/auth/client' // also exported from '@sylphx/sdk'

const auth = createAuthClient({ publishableKey: 'sylphx_pk_live_...' })
const config = await auth.config() // methods, social providers, branding
const { session, user } = await auth.signInWithPassword({ email, password })
await auth.getSession()
await auth.signOut()

// Social sign-in is a navigation; the callback appends ?auth_ticket=...
// (config().ticketParam names it)
location.assign(auth.oauthStartUrl('google', { redirectUrl: location.href }))
await auth.redeemTicket(new URLSearchParams(location.search).get('auth_ticket')!)
```

- Every call carries `publishable_key` (or `instance`, the public slug) in the
  query string, same-origin or not: a browser preflight has no `Authorization`,
  and the query is where Auth learns the environment before it answers CORS.
  An existing query is kept and the parameter is never duplicated. The key is
  never sent as a Bearer.
- Options: `publishableKey` or `instance` (exactly one), `baseUrl`
  (default `https://api.sylphx.com`), `fetch`, `credentials` (default `'omit'`;
  `'include'` is opt-in), `sessionToken` (to restore a session).
- Add your app's origin to `allowed_origins` on the environment's Auth Config
  to make browsers refuse every origin you did not name.
- Errors are `AuthClientError` subclasses keyed on the service's `code`
  (`AuthUnauthorizedError`, `AuthMfaRequiredError`, `AuthRateLimitedError`
  with `retryAfterSeconds`, `AuthNetworkError`, ...), not `SylphxError`.

### Consent-gated signup attribution with Signal

On sign-in entry, initialize `createSignalBrowser({ ingest: { apiKey: publishableKey } })`
and `createAuthClient({ publishableKey })` in the same browser document. Both use the page origin as the default Signal
rendezvous scope. If you set an explicit Auth `baseUrl` different from the Signal
measurement origin, set Auth's `signalBaseUrl` to the Signal origin (including the
page origin when Signal uses the default). This does not change Auth's own API
routing. Initialize before the
user starts signing in so the SDK can prepare a binding in the background. The
first eligible `continue`, `signUp`, or `oauthStartUrl` call can use the prepared
binding. Build the OAuth URL when starting navigation, not during render.
Missing consent, Global Privacy Control, and unavailable attribution leave Auth
unchanged. Only Auth emits `sign_up`, after account creation.

For `ContinueSignInForm`, pass `signalSignupAttribution={{ publishableKey }}` only
if the same-origin `begin` adapter accepts the optional `signal_signup_binding_id`.
If Signal uses a custom `ingest.baseUrl`, pass it as `signalSignupAttribution.baseUrl`.
The adapter forwards the binding to Auth's `POST /v1/client/continue`. Do not forward it on verify,
password sign-in, standalone magic-link sign-in, or generic `/authorize`.

### The session is a bearer token in JavaScript (XSS trade-off)

There is no cookie mode. The client asks for `session_mode: "browser"`, so the
session token is a bearer value that page script holds. A script injected into
your page (XSS) can read it. Keep the token out of URLs and logs, and keep a
strict Content-Security-Policy.

If your app has a backend and needs an HttpOnly cookie, use the server (BFF)
pattern instead: the page only ever holds a one-time ticket, and your server
redeems it with the secret key and sets the cookie on your own origin.

```ts
// Browser: sign in with the default server mode; hand the ticket to your backend.
const res = await fetch(`https://api.sylphx.com/v1/client/sign-in/password?publishable_key=${pk}`, {
	method: 'POST',
	headers: { 'content-type': 'application/json' },
	body: JSON.stringify({ email, password }), // session_mode defaults to "server"
})
const { ticket } = await res.json()
await fetch('/auth/session', { method: 'POST', body: JSON.stringify({ ticket }) })

// Your server (secret key stays here; forward the browser's User-Agent):
const redeemed = await fetch('https://api.sylphx.com/v1/client/tickets:redeem', {
	method: 'POST',
	headers: {
		authorization: `Bearer ${process.env.SYLPHX_AUTH_SECRET_KEY}`,
		'content-type': 'application/json',
		'user-agent': request.headers.get('user-agent') ?? '',
	},
	body: JSON.stringify({ ticket }),
})
const { session } = await redeemed.json()
// Set-Cookie: session=<session.token>; HttpOnly; Secure; SameSite=Lax
```

`@sylphx/nextjs` ships this pattern as a route handler.

## Browser file uploads

Import the handwritten helper from `@sylphx/sdk/browser-upload`. Files up to and
including 5 MiB use a single presigned PUT; larger files use sequential S3
multipart requests. `XMLHttpRequest.upload` supplies byte progress (bytes sent,
not proof of completion); only the resolved promise means completion succeeded.

```ts
import { localUploadCheckpoint, uploadBrowserFile } from '@sylphx/sdk/browser-upload'
import type { BrowserUploadBackend } from '@sylphx/sdk/browser-upload'

// Your authenticated application backend implements these operations.
const backend: BrowserUploadBackend = applicationUploadBackend
const checkpoint = localUploadCheckpoint(`${accountId}/${bucketId}/${objectKey}`)
const controller = new AbortController()
const uploaded = await uploadBrowserFile({
  key: objectKey,
  file: fileInput.files![0]!,
  backend,
  checkpoint,
  signal: controller.signal,
  onProgress: ({ loaded, total, resumed }) => renderProgress(loaded, total, resumed),
})
console.log(uploaded.sha256) // full-file SHA-256 in lowercase hex, NOT an S3 ETag
```

After reload, reselect the original file and call again with the same key and
checkpoint id. The helper hashes the **whole** file before resuming, rejecting a
same-sized replacement with different bytes. It reconciles all remote parts,
including a PUT completed just before a reload interrupted checkpoint saving;
stale local part receipts do not cause skipped transfers. Each upload needs one
writer: do not run the same checkpoint/upload concurrently in multiple tabs.
The default localStorage store is optional; supply your own asynchronous store
(e.g. IndexedDB). Storage failures reject instead of silently losing resume state.

### Trusted-server adapter

The helper deliberately does not receive bucket credentials or an API key. Your
server uses `data.buckets.connect` and the returned S3 connection (endpoint,
region, bucket, pathStyle, temporary credentials) with an S3-compatible signer:

| Adapter method | Server operation |
| --- | --- |
| `put` | Presign `PutObject` for this key, size, and SHA-256 |
| `create` | `CreateMultipartUpload`; return its UploadId |
| `part` | Presign `UploadPart` for this UploadId and partNumber |
| `listParts` | `ListParts`, **following every page**, return partNumber, ETag, Size |
| `complete` | `CompleteMultipartUpload` with ordered PartNumber/ETag pairs; detect embedded XML errors even on HTTP 200 |
| `abort` | `AbortMultipartUpload` |

The returned `UploadRequest` contains the signed URL and any required headers.
Return exactly the headers covered by the signature. Where supported, use the
provided SHA-256 (hex; convert to base64 for S3 checksum headers) to require
server-side checksum validation. The helper's returned checksum identifies the
source; it does not independently read back or attest remote storage integrity.
Do not compare multipart ETags to this SHA-256. Authorize every operation against
the current user, bucket, key, and upload id; never accept browser checkpoint
contents as authorization. URLs should be short-lived and renewable on each call.

Configure bucket CORS to allow your browser origin, PUT and signed headers, and
**expose `ETag`**. Missing ETag stops multipart completion rather than inventing a
receipt. The helper never persists signed URLs, access keys or credentials.
Checkpoints do contain object key, upload id, file size, SHA-256 and part receipts;
clear them on logout if those identifiers are sensitive.

Errors and cancellation keep multipart state so a later call can resume; there
is no automatic network retry. Use `abortBrowserUpload(backend, checkpoint)` to
abort remotely and then clear state. Apply a bucket lifecycle rule to expire
abandoned multipart uploads (a browser may close immediately after creation).
If completion succeeded but its response/checkpoint cleanup was lost, reconcile
object existence/checksum on your server before discarding the stale checkpoint.
Do not blindly restart or overwrite the object. The helper does not automatically
recover this ambiguous-completion case or a server-expired upload id.

Requires a secure browser context with Web Crypto, Blob, XHR, and (for the default
checkpoint store) localStorage. SHA-256 currently buffers the entire source in
memory; applications must set a file-size limit suitable for their target devices.

## Identifier-first Auth

`createAuthClient` (also exported from `@sylphx/sdk/auth/client`) supports
`continue({ email, method?, captchaToken?, sessionMode? })` and
`continueVerify({ flow, code, factorProofs? })`. Continue returns either
`{ step: 'password' }` or `{ step: 'email_otp', flow, expiresIn }`.
`method: 'email_otp'` explicitly selects the email fallback.

Continue defaults to `sessionMode: 'server'`: verification returns
`{ ticket, expiresIn }`. Send that one-time ticket to your backend for redemption
with the secret key and an HttpOnly session cookie. Only explicit
`sessionMode: 'browser'` returns `{ user, session }` and remembers the bearer.
Do not pass a secret key to this client. Existing password sign-in still uses
browser mode.

A server proxy must supply `userAgent` in `createAuthClient` options with the
original browser's User-Agent. Both Continue calls forward it unchanged; a
browser calls directly and supplies the header itself. The flow is bound to
that header. `AuthMfaRequiredError` (401) permits retrying the same flow with
`factorProofs`. `AuthRateLimitedError` (429) exposes `retryAfterSeconds` from
`Retry-After`, falling back to the JSON `retry_after` field. Neither call is
automatically replayed.

Tests can inject `createContinueMock({ publishableKey })` from
`@sylphx/sdk/auth/continue-mock` as the client’s `fetch` and read test codes
from its `outbox`. See the [wire contract and mock limits](../../docs/services/contracts/auth-client-continue.md).

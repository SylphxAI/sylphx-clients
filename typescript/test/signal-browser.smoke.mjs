// Optional HTTPS smoke. Build the SDK and install Playwright + Chromium first.
// Run: node test/signal-browser.smoke.mjs (or set CHROMIUM_PATH to a local Chromium).
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdtemp, readFile, rm } from 'node:fs/promises'
import { createServer } from 'node:https'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const { chromium } = createRequire(import.meta.url)('playwright')
const tls = await mkdtemp(join(tmpdir(), 'signal-smoke-'))
const events = []
const bindings = []
let delayedAck
let server
let browser
try {
	const key = join(tls, 'key.pem')
	const cert = join(tls, 'cert.pem')
	execFileSync(
		'openssl',
		[
			'req',
			'-x509',
			'-newkey',
			'rsa:2048',
			'-nodes',
			'-days',
			'1',
			'-subj',
			'/CN=localhost',
			'-keyout',
			key,
			'-out',
			cert,
		],
		{ stdio: 'ignore' },
	)
	server = createServer(
		{ key: await readFile(key), cert: await readFile(cert) },
		async (req, res) => {
			const pathname = req.url
			if (
				req.method === 'POST' &&
				(pathname === '/v1/analytics/events:batch' ||
					pathname === '/v1/events/attribution_bindings')
			) {
				const chunks = []
				for await (const chunk of req) chunks.push(chunk)
				const payload = JSON.parse(Buffer.concat(chunks).toString())
				if (pathname === '/v1/events/attribution_bindings') {
					bindings.push(payload)
					res.writeHead(201, { 'Content-Type': 'application/json' }).end(
						JSON.stringify({
							binding_id: 'binding',
							checkout_session_id: payload.checkout_session_id,
							processor_session_id: null,
							expires_at: '2030-01-01T00:00:00Z',
						}),
					)
				} else {
					events.push(...payload.events)
					const ack = () =>
						res
							.writeHead(202, { 'Content-Type': 'application/json' })
							.end(JSON.stringify({ accepted_events: payload.events.length }))
					if (payload.events.some((event) => event.event_name === 'hold_ack')) delayedAck(ack)
					else ack()
				}
			} else if (
				pathname &&
				/^\/sdk\/(?:signal(?:\/[a-z]+)?|auth\/signup-attribution)\.js$/.test(pathname)
			) {
				res.writeHead(200, { 'Content-Type': 'text/javascript' })
				res.end(await readFile(new URL(`../dist/${pathname.slice(5)}`, import.meta.url)))
			} else {
				res
					.writeHead(200, {
						'Content-Type': 'text/html',
						'Content-Security-Policy': "connect-src 'self'",
					})
					.end(
						'<!doctype html><base href="https://unused.example.test/"><title>Signal HTTPS smoke</title>',
					)
			}
		},
	)
	await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
	const origin = `https://127.0.0.1:${server.address().port}`
	browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM_PATH })
	const context = await browser.newContext({ ignoreHTTPSErrors: true })
	const page = await context.newPage()
	const init = async (tab, gpc = false) =>
		tab.evaluate(async (gpc) => {
			const { createSignalBrowser } = await import(new URL('/sdk/signal.js', location.origin).href)
			window.signalSmoke = createSignalBrowser({
				requireExplicitConsent: true,
				autocapture: false,
				gpc,
				getMetaConsent: () => 'granted',
				ingest: {
					apiKey: ['sylphx', 'pk', 'test'].join('_'),
					linkAnonymousForErasure: true,
				},
			})
		}, gpc)
	const view = (tab, path) => tab.evaluate((path) => window.signalSmoke.pageView(path), path)
	const storage = (tab) =>
		tab.evaluate(() => ({
			anon: localStorage.getItem('sylphx.signal.v1.anonymous'),
			session: sessionStorage.getItem('sylphx.signal.v1.session'),
			cookie: document.cookie,
		}))
	const empty = { anon: null, session: null, cookie: '' }
	await page.goto(origin)
	assert.equal(await page.evaluate(() => isSecureContext), true)
	await init(page)
	assert.equal(await view(page, '/pre-grant'), false)
	assert.deepEqual(await storage(page), empty)
	assert.equal(events.length, 0)
	await page.evaluate(() => window.signalSmoke.setConsent('analytics_only'))
	assert.equal(await view(page, '/first'), true)
	await page.reload()
	await init(page)
	assert.equal(await view(page, '/reload'), true)
	assert.equal(events[1].distinct_id, events[0].distinct_id)
	assert.equal(events[1].session_id, events[0].session_id)
	const tab = await context.newPage()
	await tab.goto(origin)
	await init(tab)
	assert.equal(await view(tab, '/other-tab'), true)
	assert.equal(events[2].distinct_id, events[0].distinct_id)
	assert.notEqual(events[2].session_id, events[0].session_id)
	await tab.evaluate(() => window.signalSmoke.setConsent('denied'))
	assert.deepEqual(await storage(tab), empty)
	await page.waitForFunction(() => !sessionStorage.getItem('sylphx.signal.v1.session'))
	assert.deepEqual(await storage(page), empty)
	assert.equal(await view(page, '/withdrawn'), false)
	await init(tab, true)
	await tab.evaluate(() => window.signalSmoke.setConsent('analytics_only'))
	assert.equal(await view(tab, '/gpc'), false)
	assert.deepEqual(await storage(tab), empty)
	assert.equal(events.length, 3)
	const bind = (tab, bindingMode = 'managed-only') =>
		tab.evaluate(async (bindingMode) => {
			try {
				await window.signalSmoke.bindCheckoutAttribution(
					{ checkoutSessionId: 'checkout' },
					{
						apiKey: ['sylphx', 'pk', 'test'].join('_'),
						bindingMode,
						gaMeasurementId: 'G-TEST',
						pageLocation: new URL('/landing', location.origin),
					},
				)
				return 'bound'
			} catch (error) {
				return error.name
			}
		}, bindingMode)
	const capture = (tab) => tab.evaluate(() => window.signalSmoke.capture())
	const track = (tab, eventName) =>
		tab.evaluate((eventName) => window.signalSmoke.track({ eventName }), eventName)
	const oldLanding = '/landing?utm_source=before&gclid=OldGoogle&fbclid=OldMeta'
	await page.goto(origin + oldLanding)
	await init(page)
	await page.evaluate(() => window.signalSmoke.setConsent('granted'))
	await page.evaluate(() => {
		const now = Date.now()
		for (const cookie of [
			'_ga=GA1.2.123.456',
			'_ga_TEST=GS1.1.1700000000.2',
			'_fbp=fb.1.' + now + '.456',
			'_fbc=fb.1.' + now + '.OldMeta',
		])
			document.cookie = cookie + '; Path=/; Secure'
	})
	const oldCookies = await context.cookies(origin)
	assert.equal(oldCookies.length, 4)
	// Deliberately keep a second tab's old touch, tab session and proof live during reset.
	await tab.goto(origin + oldLanding)
	await init(tab)
	assert.equal(await capture(tab).then((touch) => touch.gclid), 'OldGoogle')
	assert.equal(await track(page, 'before_reset'), true)
	assert.equal(await bind(page), 'bound')
	assert.equal(await bind(tab), 'AbortError')
	const before = bindings.at(-1)
	assert.ok(
		before.signal_distinct_id && before.signal_session_id && before.signal_anonymous_commitment,
	)
	assert.equal(before.ga_client_id, '123.456')
	assert.equal(before.ga_session_id, '1700000000')
	assert.match(before.fbp, /\.456$/)
	assert.match(before.fbc, /\.OldMeta$/)
	const ackReady = new Promise((resolve) => {
		delayedAck = resolve
	})
	const pending = track(tab, 'hold_ack')
	const release = await ackReady
	const stale = events.at(-1)
	assert.ok(stale.anonymous_commitment)
	assert.equal(
		await tab.evaluate(
			() => JSON.parse(sessionStorage.getItem('sylphx.signal.v1.anonymous-proof')).acknowledged,
		),
		false,
	)
	await page.evaluate(() => window.signalSmoke.reset())
	assert.deepEqual(await capture(page), {}) // unchanged URL must not restamp old click IDs
	assert.equal(await page.evaluate(() => localStorage.getItem('sylphx.signal.v1.touch')), null)
	release()
	assert.equal(await pending, true) // the already-sent request may succeed, but cannot grant provenance
	assert.equal(
		await tab.evaluate(
			() =>
				JSON.parse(sessionStorage.getItem('sylphx.signal.v1.anonymous-proof') ?? 'null')
					?.acknowledged ?? false,
		),
		false,
	)
	assert.equal(await bind(tab), 'AbortError')
	assert.equal(bindings.length, 1)
	assert.deepEqual(await capture(tab), {})
	await tab.goto(origin + '/clean')
	await init(tab)
	await tab.reload()
	await init(tab)
	assert.deepEqual(await capture(tab), {})
	assert.equal(await bind(tab), 'AbortError')
	assert.equal(bindings.length, 1)
	assert.equal(await bind(tab, 'ordinary'), 'bound')
	const clean = bindings.at(-1)
	assert.deepEqual(clean.consent, before.consent)
	for (const field of [
		'fbc',
		'fbp',
		'ga_client_id',
		'ga_session_id',
		'gclid',
		'gclid_first_seen_at',
		'signal_distinct_id',
		'signal_session_id',
		'signal_anonymous_commitment',
	])
		assert.equal(clean[field], undefined, field)
	assert.equal(new URL(clean.page_location).search, '')
	assert.deepEqual(await context.cookies(origin), oldCookies)

	const landing = '/new?utm_source=after&gclid=NewGoogle&fbclid=NewMeta'
	await tab.goto(origin + landing)
	await init(tab)
	const seen = await capture(tab)
	assert.equal(seen.gclid, 'NewGoogle')
	assert.equal(seen.fbclid, 'NewMeta')
	assert.equal(await bind(tab), 'AbortError')
	assert.equal(await track(tab, 'after_reset'), true)
	const fresh = events.at(-1)
	assert.equal(await bind(tab), 'bound')
	const after = bindings.at(-1)
	assert.deepEqual(after.consent, before.consent)
	assert.equal(after.signal_distinct_id, fresh.distinct_id)
	assert.equal(after.signal_session_id, fresh.session_id)
	assert.equal(after.signal_anonymous_commitment, fresh.anonymous_commitment)
	for (const field of ['signal_distinct_id', 'signal_session_id', 'signal_anonymous_commitment'])
		assert.notEqual(after[field], before[field], field)
	assert.equal(after.gclid, 'NewGoogle')
	assert.equal(after.gclid_first_seen_at, seen.firstSeenAt.gclid)
	assert.equal(after.fbc, ['fb', '1', seen.firstSeenAt.fbclid, 'NewMeta'].join('.'))
	assert.equal(new URL(after.page_location).searchParams.get('utm_source'), 'after')
	for (const field of ['fbp', 'ga_client_id', 'ga_session_id'])
		assert.equal(after[field], undefined, field)
	assert.deepEqual(await context.cookies(origin), oldCookies)

	await tab.goto(origin + landing)
	await init(tab, true)
	assert.equal(await track(tab, 'gpc_after_reset'), false)
	assert.equal(await bind(tab), 'AbortError')
	assert.equal(await bind(tab, 'ordinary'), 'bound')
	const denied = bindings.at(-1)
	assert.deepEqual(Object.keys(denied).sort(), ['checkout_session_id', 'consent', 'gpc'])
	assert.equal(denied.gpc, true)
	assert.equal(denied.consent.analytics_storage, 'denied')
	assert.equal(denied.consent.meta_capi, 'denied')
	assert.equal(
		await tab.evaluate(() => localStorage.getItem('sylphx.signal.v1.consent')),
		'granted',
	)
	assert.deepEqual(await context.cookies(origin), oldCookies)
	process.stdout.write(
		JSON.stringify({
			chromium: await browser.version(),
			https: true,
			reload: true,
			crossTab: true,
			withdrawal: true,
			accountReset: true,
			latePeerAckRefused: true,
			oldCookiesUntouchedAndRefused: true,
			freshUrlWithExactAckBound: true,
			gpc: true,
			acceptedEvents: events.length,
		}),
	)
} finally {
	await browser?.close()
	if (server?.listening) await new Promise((resolve) => server.close(resolve))
	await rm(tls, { recursive: true, force: true })
}

import { afterEach, expect, test } from 'bun:test'
import { createSignalBrowser, type SignalBrowserOptions } from '../src/signal.js'

const restore = new Map<string, PropertyDescriptor | undefined>()
afterEach(() => {
	for (const [k, descriptor] of restore) {
		if (descriptor) Object.defineProperty(globalThis, k, descriptor)
		else Reflect.deleteProperty(globalThis, k)
	}
	restore.clear()
})

function browser(url = '/pricing', referrer = 'https://www.google.com/search?q=never-share') {
	const location = new URL(url, 'https://example.com')
	const storage = () => {
		const values = new Map<string, string>()
		return {
			getItem: (key: string) => values.get(key) ?? null,
			setItem: (key: string, value: string) => values.set(key, value),
			removeItem: (key: string) => values.delete(key),
		}
	}
	function change(this: object, _value: unknown, _title: string, url?: string) {
		if (this !== history) throw new TypeError('receiver')
		if (url) location.href = new URL(url, location).href
	}
	const history = { pushState: change, replaceState: change }
	const win = Object.assign(new EventTarget(), {
		location,
		history,
		localStorage: storage(),
		sessionStorage: storage(),
	})
	const doc = Object.assign(new EventTarget(), {
		visibilityState: 'visible',
		referrer,
		baseURI: location.origin,
		scrollingElement: { scrollTop: 0, scrollHeight: 900, clientHeight: 400 },
	})
	const nav = { globalPrivacyControl: false }
	for (const [key, value] of Object.entries({ window: win, document: doc, navigator: nav })) {
		restore.set(key, Object.getOwnPropertyDescriptor(globalThis, key))
		Object.defineProperty(globalThis, key, { configurable: true, value })
	}
	type Row = {
		event_name: string
		event_id: string
		distinct_id: string
		session_id: string
		is_error: boolean
		properties: Record<string, unknown>
	}
	const rows: Row[] = []
	const requests: RequestInit[] = []
	const transport = (async (_url, init) => {
		if (init) requests.push(init)
		rows.push(...JSON.parse(String(init?.body)).events)
		return Response.json({ accepted_events: 1 }, { status: 202 })
	}) as typeof fetch
	const create = (override?: SignalBrowserOptions) =>
		createSignalBrowser({
			region: 'ROW',
			ingest: { apiKey: ['sylphx', 'pk', 'test'].join('_'), fetch: transport },
			...override,
		})
	const names = () => rows.map((row) => row.event_name)
	const fire = (type: string, path: object[], extra?: object) => {
		const event = Object.assign(new Event(type), { composedPath: () => path }, extra)
		doc.dispatchEvent(event)
	}
	return { create, names, history, change, location, doc, win, nav, rows, requests, fire }
}

function element(tagName: string, attributes: Record<string, string> = {}) {
	return {
		tagName,
		getAttribute: (key: string) => attributes[key] ?? null,
		get value(): never {
			throw new Error('SDK must never read a control value')
		},
		get textContent(): never {
			throw new Error('SDK must never read DOM text')
		},
	}
}

test('default captures initial and SPA pathname changes once, then authenticated keepalive leave', () => {
	const { create, names, history, location, doc, win, rows, requests } = browser(
		'/pricing?utm_source=google&utm_medium=cpc&gclid=private-click&token=private-token#private',
	)
	const sdk = create()
	expect(rows[0]?.properties).toEqual({
		path: '/pricing',
		referrer_host: 'www.google.com',
		utm_source: 'google',
		utm_medium: 'cpc',
	})
	history.pushState({}, '', '/pricing?utm_source=bing#different')
	doc.scrollingElement.scrollTop = 320
	doc.dispatchEvent(new Event('scroll'))
	doc.scrollingElement.scrollTop = 10
	doc.dispatchEvent(new Event('scroll'))
	history.pushState({}, '', '/checkout/customer%40example.com?session=private-url')
	history.replaceState({}, '', '/settings')
	location.pathname = '/pricing'
	win.dispatchEvent(new Event('popstate'))
	win.dispatchEvent(new Event('popstate'))
	doc.visibilityState = 'hidden'
	doc.dispatchEvent(new Event('visibilitychange'))
	win.dispatchEvent(new Event('pagehide'))
	expect(names()).toEqual([
		'$pageview',
		'$pageleave',
		'$pageview',
		'$pageleave',
		'$pageview',
		'$pageleave',
		'$pageview',
		'$pageleave',
	])
	expect(rows[1]?.properties).toMatchObject({
		path: '/pricing',
		utm_source: 'google',
		max_scroll_pct: 64,
	})
	expect(rows[1]?.properties.duration_ms).toBeGreaterThanOrEqual(0)
	expect(rows[2]?.properties).toEqual({ path: '/checkout/:redacted' })
	expect(
		requests.every(
			(init) =>
				init.keepalive && init.credentials === 'omit' && init.referrerPolicy === 'no-referrer',
		),
	).toBe(true)
	expect(JSON.stringify(rows)).not.toMatch(/private|customer|gclid/)
	expect(new Set(rows.map(({ event_id }) => event_id)).size).toBe(rows.length)
	sdk.destroy()
})

test('send only public UTM values (including cross-promo) under analytics-only consent', () => {
	const { create, rows } = browser(
		'/pricing?utm_source=other-app&utm_medium=cross-promo&utm_campaign=launch&utm_content=banner&utm_term=brand',
	)
	const sdk = create({
		requireExplicitConsent: true,
		autocapture: {
			utm: {
				utm_source: ['other-app'],
				utm_campaign: ['launch'],
				utm_content: ['banner'],
				utm_term: ['brand'],
			},
		},
	})
	expect(rows).toEqual([])
	sdk.setConsent('analytics_only')
	expect(rows[0]?.properties).toMatchObject({
		utm_source: 'other-app',
		utm_medium: 'cross-promo',
		utm_campaign: 'launch',
		utm_content: 'banner',
		utm_term: 'brand',
	})
	sdk.destroy()
})

test('DOM events emit structure only, do not capture controls or private subtrees', () => {
	const { create, rows, fire } = browser('/checkout?fbclid=raw-click&utm_campaign=eyJsecret')
	const sdk = create({
		autocapture: { elementIds: ['pricing-link'], hosts: ['example.com'], actions: ['see-plans'] },
	})
	fire('click', [
		element('span'),
		element('A', {
			'data-sylphx-action': 'pricing',
			id: 'pricing-link',
			href: '/pricing?email=ada@example.net#token',
		}),
	])
	fire('click', [element('div', { 'data-sylphx-event': 'see-plans' })])
	fire('click', [
		element('div', { role: 'button', 'data-sylphx-action': 'anon-bearer-secret', id: 'Ada_Smith' }),
	])
	fire('click', [
		element('a', { href: 'https://person-id.example.net/pricing?access_token=secret' }),
	])
	const button = element('button')
	for (const target of [
		element('input', { type: 'password' }),
		element('input', { type: 'email' }),
		element('textarea'),
		element('select'),
		element('input', { autocomplete: 'cc-number' }),
		element('div', { autocomplete: 'tel-national' }),
		element('div', { contenteditable: '' }),
	])
		fire('click', [target, button])
	fire('click', [button, element('section', { 'data-sylphx-no-capture': '' })])
	fire('submit', [element('form'), element('div', { 'data-sylphx-no-capture': 'true' })])
	fire('submit', [element('form', { 'data-sylphx-action': 'submit', action: '/p?secret' })])
	expect(rows.slice(1).map(({ event_name, properties }) => [event_name, properties])).toEqual([
		[
			'$autocapture',
			{
				path: '/checkout',
				interaction_type: 'click',
				role: 'link',
				tag: 'a',
				action: 'pricing',
				element_id: 'pricing-link',
				href_path: '/pricing',
				href_host: 'example.com',
			},
		],
		[
			'$autocapture',
			{
				path: '/checkout',
				interaction_type: 'click',
				role: 'action',
				tag: 'div',
				action: 'see-plans',
			},
		],
		['$autocapture', { path: '/checkout', interaction_type: 'click', role: 'button', tag: 'div' }],
		['$autocapture', { path: '/checkout', interaction_type: 'click', role: 'link', tag: 'a' }],
		[
			'$autocapture',
			{
				path: '/checkout',
				interaction_type: 'submit',
				role: 'form',
				tag: 'form',
				action: 'submit',
			},
		],
	])
	expect(JSON.stringify(rows)).not.toMatch(/example\.net|Ada_Smith|raw-click|eyJsecret/)
	sdk.destroy()
})

test('errors never forward names, messages, stack, cause, or arbitrary HTTP code', async () => {
	const { create, rows, win } = browser('/account/Ada_Smith?utm_source=abc123')
	const sdk = create({ autocapture: { pageViews: false, errorCodes: ['UPSTREAM_FAILURE'] } })
	const secret = 'email@example.net Bearer abc.xyz card 4111111111111111'
	const error = Object.assign(new TypeError(secret), { name: secret, stack: secret, cause: secret })
	win.dispatchEvent(
		Object.assign(new Event('error'), {
			error,
			message: secret,
			filename: 'https://cdn.com/?' + secret,
		}),
	)
	win.dispatchEvent(
		Object.assign(new Event('unhandledrejection'), {
			reason: {
				secret,
				get stack() {
					throw Error('unsafe getter')
				},
			},
		}),
	)
	expect(
		await sdk.reportHttpError({
			httpStatus: 503,
			errorCode: 'UPSTREAM_FAILURE',
			path: '/api/card-4111111111111111?secret=yes',
		}),
	).toBe(true)
	expect(await sdk.reportHttpError({ httpStatus: 401, errorCode: 'password_xyz' })).toBe(true)
	expect(await sdk.reportHttpError({ httpStatus: 200 })).toBe(false)
	expect(await sdk.track({ eventName: '$error' })).toBe(false)
	expect(
		rows.map(({ event_name, properties, is_error }) => [event_name, properties, is_error]),
	).toEqual([
		['$exception', { error_type: 'runtime', error_class: 'TypeError' }, true],
		['$exception', { error_type: 'unhandled_rejection', error_class: 'unknown' }, true],
		[
			'$error',
			{ error_code: 'UPSTREAM_FAILURE', http_status: 503, path: '/:redacted/:redacted' },
			true,
		],
		['$error', { error_code: 'HTTP_401', http_status: 401, path: '/account/:redacted' }, true],
	])
	sdk.destroy()
})

test('withdrawal and GPC stop collection; teardown restores the shared history wrapper', () => {
	const { create, names, change, history, nav, fire, win } = browser()
	const sdk = create({ requireExplicitConsent: true })
	const patch = history.pushState
	const optedOut = create({ autocapture: false })
	expect(names()).toEqual([])
	expect(history.pushState).toBe(patch)
	fire('click', [element('button')])
	sdk.setConsent('analytics_only')
	fire('click', [element('button')])
	nav.globalPrivacyControl = true
	history.pushState({}, '', '/checkout')
	fire('click', [element('button')])
	nav.globalPrivacyControl = false
	sdk.setConsent('denied')
	win.dispatchEvent(new Event('pagehide'))
	expect(names()).toEqual(['$pageview', '$autocapture'])
	sdk.destroy()
	sdk.dispose()
	expect(history.pushState).toBe(change)
	optedOut.dispose()
	sdk.setConsent('granted')
	win.dispatchEvent(new Event('pageshow'))
	history.pushState({}, '', '/settings')
	fire('click', [element('button')])
	expect(names()).toEqual(['$pageview', '$autocapture'])
})

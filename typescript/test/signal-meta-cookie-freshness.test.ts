import { afterEach, beforeEach, expect, jest, test } from 'bun:test'
import {
	cleanAttribution,
	parseAttributionCookies,
	signalAdFields,
	signalClickIdMaxAgeMs,
} from '../src/signal/attribution.js'

const now = Date.parse('2026-11-27T00:00:00Z')
const skew = 5 * 60_000
const maxAge = signalClickIdMaxAgeMs
const observedAt = now - 60_000
const fbclid = 'Observed.Click'
const touch = { fbclid, firstSeenAt: { fbclid: observedAt } }
const fbp = (at: number | string) => `fb.1.${at}.56789`
const fbc = (at: number, click = fbclid) => `fb.2.${at}.${click}`

beforeEach(() => {
	jest.spyOn(Date, 'now').mockReturnValue(now)
})
afterEach(() => jest.restoreAllMocks())

test.each([now - maxAge, now, now + skew])('keeps an unchanged fresh _fbp (%d)', (at) => {
	const value = fbp(at)
	expect(parseAttributionCookies(`_fbp=${value}`)).toEqual({ fbp: value })
})

test.each([
	now - maxAge - 1,
	now + skew + 1,
	'bad',
	'0',
	'9007199254740993',
])('drops stale, over-skew, or malformed _fbp (%s) without dropping GA', (at) => {
	expect(parseAttributionCookies(`_fbp=${fbp(at)}; _ga=GA1.2.123.456`)).toEqual({
		gaClientId: '123.456',
	})
})

test.each([
	observedAt,
	observedAt + 1,
])('keeps a fresh same-click _fbc at or after first sight (%d)', (at) => {
	const value = fbc(at)
	expect(signalAdFields(touch, { fbc: value }, fbclid).fbc).toBe(value)
})

test.each([
	fbc(observedAt - 1),
	fbc(observedAt, 'Wrong.Click'),
	fbc(now + skew + 1),
	undefined,
])('derives only from original eligible first sight for a rejected or absent cookie (%s)', (value) => {
	const fields = signalAdFields(touch, value ? { fbc: value } : {}, fbclid)
	expect(fields.fbc).toBe(`fb.1.${observedAt}.${fbclid}`)
	expect(fields).not.toHaveProperty('fbclid')
	expect(fields).not.toHaveProperty('fbclid_first_seen_at')
})

test.each([
	undefined,
	now - maxAge - 1,
	now + skew + 1,
])('does not revive a supplied click with missing or ineligible first sight (%s)', (at) => {
	const input = at === undefined ? { fbclid } : { fbclid, firstSeenAt: { fbclid: at } }
	const cookies = { fbc: fbc(now) }
	expect(signalAdFields(input, cookies, fbclid).fbc).toBeUndefined()
	expect(signalAdFields(cleanAttribution(input), cookies, fbclid).fbc).toBeUndefined()
})

test('a cookie alone needs to be fresh and cannot stand in for another supplied click', () => {
	const value = fbc(now)
	expect(signalAdFields({}, { fbc: value }).fbc).toBe(value)
	expect(signalAdFields({}, { fbc: fbc(now - maxAge - 1) }).fbc).toBeUndefined()
	expect(signalAdFields({}, { fbc: value }, 'Other.Click').fbc).toBeUndefined()
})

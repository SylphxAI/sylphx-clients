import { type AuthLocale, catalogs } from './messages.js'

export const DEFAULT_AUTH_LOCALE: AuthLocale = 'en'

/** Match a BCP 47 hint to a shipped language. Explicit script wins over inferred script. */
export function matchAuthLocale(preference: string): AuthLocale | undefined {
	let locale: Intl.Locale
	try {
		locale = new Intl.Locale(preference)
	} catch {
		return undefined
	}
	if (Object.hasOwn(catalogs, locale.baseName)) return locale.baseName as AuthLocale
	if (locale.language === 'zh') {
		const script = locale.maximize().script
		return script === 'Hant' ? 'zh-Hant' : script === 'Hans' ? 'zh-Hans' : undefined
	}
	if (Object.hasOwn(catalogs, locale.language)) return locale.language as AuthLocale
	if (locale.language === 'pt' && locale.maximize().region === 'BR') return 'pt-BR'
	return undefined
}

/** Select the first supported language without relying on the host's locale. */
export function resolveAuthLocale(preferences: readonly string[]): AuthLocale {
	for (const preference of preferences) {
		const locale = matchAuthLocale(preference)
		if (locale) return locale
	}
	return DEFAULT_AUTH_LOCALE
}

/** Format a countdown without assuming digit shapes, spacing or translated unit order. */
export function authSecondsFormat(locale: string): Intl.NumberFormat {
	return new Intl.NumberFormat(locale, { style: 'unit', unit: 'second', unitDisplay: 'short' })
}

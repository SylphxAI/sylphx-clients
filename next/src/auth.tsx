import { cookies, headers } from 'next/headers.js'
import { redirect } from 'next/navigation.js'
import type { ReactNode } from 'react'
import { type AuthOptions, createSignInActions, type SignInState } from './auth-actions.js'
import { type Appearance, SignInForm } from './auth-client.js'
import {
	extractBearerOrCookieToken,
	type NextAuthSession,
	type NextVerifyAuthOptions,
	verifyNextSessionToken,
} from './auth-server.js'

export type { AuthOptions } from './auth-actions.js'
export type { Appearance } from './auth-client.js'
export type { NextAuthSession, NextVerifyAuthOptions } from './auth-server.js'
export { verifyNextSessionToken } from './auth-server.js'

export interface SignInProps {
	auth: AuthOptions
	appearance?: Appearance
	/** Pass searchParams.auth_ticket from this app's OAuth return page. */
	ticket?: string
}
async function actions(auth: AuthOptions) {
	const incoming = await headers()
	const jar = await cookies()
	return createSignInActions(auth, {
		userAgent: incoming.get('user-agent') ?? '',
		redirect,
		setCookie: (name, value, options) => {
			jar.set(name, value, options)
		},
	})
}

/** Server Component. The secret stays in server action closures, not serialized props. */
export async function SignIn({ auth, appearance, ticket }: SignInProps) {
	const config = await (await actions(auth)).config()
	async function submit(previous: SignInState, form: FormData) {
		'use server'
		return (await actions(auth)).submit(previous, form)
	}
	async function social(form: FormData) {
		'use server'
		return (await actions(auth)).social(form)
	}
	return (
		<SignInForm
			config={{
				branding: config.branding,
				methods: config.methods,
				social: config.social.map(({ provider, credentials }) => ({ provider, credentials })),
			}}
			action={submit}
			socialAction={social}
			appearance={appearance}
			ticket={ticket}
		/>
	)
}

/** App Router Server Component alias tailored for customer sign-up flows. */
export async function SignUp(props: SignInProps) {
	return <SignIn {...props} />
}

/** Resolves and verifies the current Next.js App Router session from cookies or Authorization header. */
export async function auth(options: NextVerifyAuthOptions): Promise<NextAuthSession | null> {
	const incoming = await headers()
	const jar = await cookies()
	const token = extractBearerOrCookieToken(incoming, jar, options.cookieName)
	if (!token) return null
	try {
		return await verifyNextSessionToken(token, options)
	} catch {
		return null
	}
}

/** Requires a verified session in a Next.js Server Component/Action or redirects to `signInUrl` (default `/sign-in`). */
export async function requireAuth(options: NextVerifyAuthOptions): Promise<NextAuthSession> {
	const session = await auth(options)
	if (!session) {
		redirect(options.signInUrl ?? '/sign-in')
	}
	return session
}

/** Renders children in Next.js Server Components only when the request has a verified Sylphx session. */
export async function SignedIn({
	auth: verifyOptions,
	children,
}: {
	auth: NextVerifyAuthOptions
	children: ReactNode | ((session: NextAuthSession) => ReactNode)
}) {
	const session = await auth(verifyOptions)
	if (!session) return null
	return typeof children === 'function' ? children(session) : children
}

/** Renders children in Next.js Server Components only when no verified Sylphx session is present. */
export async function SignedOut({
	auth: verifyOptions,
	children,
}: {
	auth: NextVerifyAuthOptions
	children: ReactNode
}) {
	const session = await auth(verifyOptions)
	if (session) return null
	return children
}

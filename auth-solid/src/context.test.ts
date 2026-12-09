import { describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { createRoot } from 'solid-js'
import type { AuthOrganization, AuthUser } from './context.js'
import {
	OrgSwitcher,
	SignedIn,
	SignedOut,
	SignIn,
	SignUp,
	SylphxAuthProvider,
	UserButton,
	useAuth,
	useOrganization,
	useUser,
} from './context.js'

const sampleUser: AuthUser = {
	id: 'usr_solid_1',
	email: 'grace@sylphx.dev',
	name: 'Grace Hopper',
	role: 'owner',
}

const sampleOrgs: AuthOrganization[] = [
	{ id: 'org_alpha', name: 'Alpha Corp', slug: 'alpha', role: 'admin' },
	{ id: 'org_beta', name: 'Beta Labs', slug: 'beta', role: 'member' },
]

describe('@sylphx/auth-solid reactive hooks & Clerk-grade components', () => {
	test('uses zero React imports anywhere in clients/auth-solid/src', () => {
		const pkg = readFileSync(resolve(import.meta.dir, '../package.json'), 'utf8')
		const ctxSource = readFileSync(resolve(import.meta.dir, 'context.tsx'), 'utf8')
		const idxSource = readFileSync(resolve(import.meta.dir, 'index.ts'), 'utf8')
		expect(pkg).not.toContain('"react"')
		expect(ctxSource).not.toContain("'react'")
		expect(idxSource).not.toContain("'react'")
	})

	test('useAuth, useUser, and useOrganization expose reactive Solid signals without DOM during SSR', () => {
		let authApi!: ReturnType<typeof useAuth>
		let userApi!: ReturnType<typeof useUser>
		let orgApi!: ReturnType<typeof useOrganization>

		createRoot((dispose) => {
			SylphxAuthProvider({
				initialUser: sampleUser,
				initialSessionId: 'ses_1',
				initialOrganizations: sampleOrgs,
				initialActiveOrganizationId: 'org_alpha',
				initialToken: 'tok_initial',
				sessionUrl: null,
				signOutUrl: null,
				organizationUrl: null,
				get children() {
					authApi = useAuth()
					userApi = useUser()
					orgApi = useOrganization()
					return null
				},
			})

			expect(authApi.isLoaded()).toBe(true)
			expect(authApi.isSignedIn()).toBe(true)
			expect(authApi.userId()).toBe('usr_solid_1')
			expect(authApi.sessionId()).toBe('ses_1')
			expect(authApi.orgId()).toBe('org_alpha')
			expect(authApi.orgRole()).toBe('admin')
			expect(userApi.user()?.email).toBe('grace@sylphx.dev')
			expect(orgApi.organization()?.name).toBe('Alpha Corp')
			expect(orgApi.organizations().length).toBe(2)
			dispose()
		})
	})

	test('setActiveOrganization and signOut reactively update Solid signals', async () => {
		let authApi!: ReturnType<typeof useAuth>
		let orgApi!: ReturnType<typeof useOrganization>
		const events: unknown[] = []

		await createRoot(async (dispose) => {
			SylphxAuthProvider({
				initialUser: sampleUser,
				initialSessionId: 'ses_2',
				initialOrganizations: sampleOrgs,
				initialActiveOrganizationId: 'org_alpha',
				sessionUrl: null,
				signOutUrl: null,
				organizationUrl: null,
				onAuthChange: (s) => events.push(s),
				get children() {
					authApi = useAuth()
					orgApi = useOrganization()
					return null
				},
			})

			await orgApi.setActive('org_beta')
			expect(authApi.orgId()).toBe('org_beta')
			expect(authApi.orgRole()).toBe('member')
			expect(orgApi.organization()?.slug).toBe('beta')

			await authApi.signOut()
			expect(authApi.isSignedIn()).toBe(false)
			expect(authApi.userId()).toBeNull()
			expect(authApi.orgId()).toBeNull()
			expect(events.length).toBe(2)
			dispose()
		})
	})

	test('exposes SignedIn, SignedOut, SignIn, SignUp, UserButton, and OrgSwitcher component factories', () => {
		expect(typeof SignedIn).toBe('function')
		expect(typeof SignedOut).toBe('function')
		expect(typeof SignIn).toBe('function')
		expect(typeof SignUp).toBe('function')
		expect(typeof UserButton).toBe('function')
		expect(typeof OrgSwitcher).toBe('function')
	})
})

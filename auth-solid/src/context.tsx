/**
 * Clerk-grade reactive SolidJS + SolidStart authentication provider, hooks, and UI components.
 *
 * Strictly zero React dependencies and 100% SSR-safe (`typeof window` / `onMount` guarded).
 */

import {
	type Accessor,
	createComponent,
	createContext,
	createSignal,
	type JSX,
	onCleanup,
	onMount,
	Show,
	useContext,
} from 'solid-js'
import { type SignInAppearance, SylphxSignIn, type SylphxSignInProps } from './sign-in.js'

/** Authenticated end-user summary exposed by `useUser()` and `useAuth()`. */
export interface AuthUser {
	readonly id: string
	readonly email?: string | null
	readonly name?: string | null
	readonly firstName?: string | null
	readonly lastName?: string | null
	readonly avatarUrl?: string | null
	readonly role?: string | null
	readonly emailVerified?: boolean
	readonly metadata?: Readonly<Record<string, unknown>>
}

/** Organization membership summary exposed by `useOrganization()` and `<OrgSwitcher />`. */
export interface AuthOrganization {
	readonly id: string
	readonly name: string
	readonly slug?: string | null
	readonly role?: string | null
	readonly imageUrl?: string | null
}

/** Initial or fetched session payload used by `<SylphxAuthProvider>`. */
export interface AuthSessionPayload {
	readonly user: AuthUser | null
	readonly sessionId?: string | null
	readonly organizations?: readonly AuthOrganization[]
	readonly activeOrganizationId?: string | null
	readonly token?: string | null
}

export interface SylphxAuthProviderProps {
	/** Preloaded SSR user from `requireAuth` / `getAuthSession` (skips initial loading flash). */
	initialUser?: AuthUser | null
	initialSessionId?: string | null
	initialOrganizations?: readonly AuthOrganization[]
	initialActiveOrganizationId?: string | null
	initialToken?: string | null
	/**
	 * Endpoint returning `{ user, sessionId, organizations, activeOrganizationId }`.
	 * Pass `null` to manage state strictly via initial props / `setSession`. Default `'/account/auth/session'`.
	 */
	sessionUrl?: string | null
	/** Endpoint called by `signOut()` (`POST`). Default `'/account/auth/sign-out'`. */
	signOutUrl?: string | null
	/** Endpoint called by `setActiveOrganization(orgId)` (`POST`). Default `'/account/auth/org'`. */
	organizationUrl?: string | null
	/** Base route prefix passed as default `routePrefix` to `<SignIn />` and `<SignUp />`. Default `'/auth'`. */
	routePrefix?: string
	/** Default sign-in destination used by `<UserButton />` when signed out. Default `'/sign-in'`. */
	signInUrl?: string
	/** Default sign-up destination. Default `'/sign-up'`. */
	signUpUrl?: string
	/** Default account/profile destination shown in `<UserButton />` menu. */
	profileUrl?: string
	/** Shared theme/appearance tokens applied across provider-descendant UI components. */
	appearance?: SignInAppearance
	fetcher?: typeof fetch
	onAuthChange?: (session: AuthSessionPayload) => void
	children: JSX.Element
}

export interface AuthContextValue {
	readonly isLoaded: Accessor<boolean>
	readonly isSignedIn: Accessor<boolean>
	readonly user: Accessor<AuthUser | null>
	readonly userId: Accessor<string | null>
	readonly sessionId: Accessor<string | null>
	readonly organizations: Accessor<readonly AuthOrganization[]>
	readonly organization: Accessor<AuthOrganization | null>
	readonly orgId: Accessor<string | null>
	readonly orgRole: Accessor<string | null>
	readonly error: Accessor<string | null>
	readonly routePrefix: string
	readonly signInUrl: string
	readonly signUpUrl: string
	readonly profileUrl: string | undefined
	readonly appearance: SignInAppearance | undefined
	getToken(): Promise<string | null>
	refresh(): Promise<AuthSessionPayload | null>
	signOut(options?: { redirectTo?: string }): Promise<void>
	setActiveOrganization(organizationId: string | null): Promise<void>
	setSession(payload: AuthSessionPayload): void
}

const AuthContext = createContext<AuthContextValue>()

function useRequiredAuthContext(hookName: string): AuthContextValue {
	const value = useContext(AuthContext)
	if (!value) {
		throw new Error(`@sylphx/auth-solid: ${hookName}() must be used inside <SylphxAuthProvider>`)
	}
	return value
}

/**
 * Top-level SolidJS authentication provider (`<SylphxAuthProvider>`).
 * Seeds reactive state immediately on SSR/hydration and refreshes only on client mount if needed.
 */
export function SylphxAuthProvider(props: SylphxAuthProviderProps) {
	const hasInitial = props.initialUser !== undefined
	const sessionUrl = props.sessionUrl === undefined ? '/account/auth/session' : props.sessionUrl
	const signOutUrl = props.signOutUrl === undefined ? '/account/auth/sign-out' : props.signOutUrl
	const orgUrl = props.organizationUrl === undefined ? '/account/auth/org' : props.organizationUrl
	const [isLoaded, setIsLoaded] = createSignal(hasInitial || sessionUrl === null)
	const [user, setUser] = createSignal<AuthUser | null>(props.initialUser ?? null)
	const [sessionId, setSessionId] = createSignal<string | null>(props.initialSessionId ?? null)
	const [organizations, setOrganizations] = createSignal<readonly AuthOrganization[]>(
		props.initialOrganizations ?? [],
	)
	const [activeOrgId, setActiveOrgId] = createSignal<string | null>(
		props.initialActiveOrganizationId ?? props.initialOrganizations?.[0]?.id ?? null,
	)
	const [token, setToken] = createSignal<string | null>(props.initialToken ?? null)
	const [error, setError] = createSignal<string | null>(null)

	const applyPayload = (payload: AuthSessionPayload) => {
		setUser(payload.user ?? null)
		setSessionId(payload.sessionId ?? null)
		if (payload.organizations !== undefined) {
			setOrganizations(payload.organizations)
		}
		if (payload.activeOrganizationId !== undefined) {
			setActiveOrgId(payload.activeOrganizationId)
		} else if (!payload.user) {
			setActiveOrgId(null)
		}
		if (payload.token !== undefined) {
			setToken(payload.token)
		}
		setError(null)
		setIsLoaded(true)
		props.onAuthChange?.(payload)
	}

	const doFetch = (): typeof fetch => props.fetcher ?? fetch

	const refresh = async (): Promise<AuthSessionPayload | null> => {
		if (!sessionUrl) {
			setIsLoaded(true)
			return {
				user: user(),
				sessionId: sessionId(),
				organizations: organizations(),
				activeOrganizationId: activeOrgId(),
				token: token(),
			}
		}
		try {
			const response = await doFetch()(sessionUrl, {
				method: 'GET',
				credentials: 'include',
				headers: { accept: 'application/json' },
			})
			if (response.status === 401) {
				const empty: AuthSessionPayload = {
					user: null,
					sessionId: null,
					organizations: [],
					activeOrganizationId: null,
					token: null,
				}
				applyPayload(empty)
				return empty
			}
			if (!response.ok) {
				setError(`Session request failed (${response.status})`)
				setIsLoaded(true)
				return null
			}
			const data = (await response.json()) as Partial<AuthSessionPayload>
			const next: AuthSessionPayload = {
				user: data.user ?? null,
				sessionId: data.sessionId ?? null,
				organizations: Array.isArray(data.organizations) ? data.organizations : [],
				activeOrganizationId: data.activeOrganizationId ?? null,
				token: data.token ?? null,
			}
			applyPayload(next)
			return next
		} catch (caught) {
			setError(caught instanceof Error ? caught.message : 'Unable to load session')
			setIsLoaded(true)
			return null
		}
	}

	onMount(() => {
		if (!hasInitial && sessionUrl) {
			void refresh()
		}
	})

	const isSignedIn = (): boolean => user() !== null
	const userId = (): string | null => user()?.id ?? null
	const organization = (): AuthOrganization | null => {
		const id = activeOrgId()
		if (!id) return null
		return organizations().find((org) => org.id === id) ?? null
	}
	const orgId = (): string | null => organization()?.id ?? null
	const orgRole = (): string | null => organization()?.role ?? null

	const signOut = async (options?: { redirectTo?: string }): Promise<void> => {
		if (signOutUrl && typeof window !== 'undefined') {
			try {
				await doFetch()(signOutUrl, {
					method: 'POST',
					credentials: 'include',
					headers: { accept: 'application/json' },
				})
			} catch {
				// Clear local state cleanly even if network fails during sign-out.
			}
		}
		applyPayload({
			user: null,
			sessionId: null,
			organizations: [],
			activeOrganizationId: null,
			token: null,
		})
		if (options?.redirectTo && typeof window !== 'undefined') {
			window.location.assign(options.redirectTo)
		}
	}

	const setActiveOrganization = async (organizationId: string | null): Promise<void> => {
		if (orgUrl && typeof window !== 'undefined') {
			const response = await doFetch()(orgUrl, {
				method: 'POST',
				credentials: 'include',
				headers: {
					'content-type': 'application/json',
					accept: 'application/json',
				},
				body: JSON.stringify({ organizationId }),
			})
			if (!response.ok) {
				throw new Error(`Unable to switch organization (${response.status})`)
			}
		}
		setActiveOrgId(organizationId)
		props.onAuthChange?.({
			user: user(),
			sessionId: sessionId(),
			organizations: organizations(),
			activeOrganizationId: organizationId,
			token: token(),
		})
	}

	const getToken = async (): Promise<string | null> => {
		if (token()) return token()
		if (sessionUrl && typeof window !== 'undefined') {
			const refreshed = await refresh()
			return refreshed?.token ?? null
		}
		return null
	}

	const value: AuthContextValue = {
		isLoaded,
		isSignedIn,
		user,
		userId,
		sessionId,
		organizations,
		organization,
		orgId,
		orgRole,
		error,
		routePrefix: props.routePrefix ?? '/auth',
		signInUrl: props.signInUrl ?? '/sign-in',
		signUpUrl: props.signUpUrl ?? '/sign-up',
		profileUrl: props.profileUrl,
		appearance: props.appearance,
		getToken,
		refresh,
		signOut,
		setActiveOrganization,
		setSession: applyPayload,
	}

	return createComponent(AuthContext.Provider, {
		value,
		get children() {
			return props.children
		},
	})
}

/** Reactive SolidJS authentication state and session actions (`useAuth()`). */
export function useAuth() {
	const ctx = useRequiredAuthContext('useAuth')
	return {
		isLoaded: ctx.isLoaded,
		isSignedIn: ctx.isSignedIn,
		userId: ctx.userId,
		sessionId: ctx.sessionId,
		orgId: ctx.orgId,
		orgRole: ctx.orgRole,
		error: ctx.error,
		getToken: ctx.getToken,
		refresh: ctx.refresh,
		signOut: ctx.signOut,
		setActiveOrganization: ctx.setActiveOrganization,
		setSession: ctx.setSession,
	}
}

/** Reactive SolidJS signed-in user signal (`useUser()`). */
export function useUser() {
	const ctx = useRequiredAuthContext('useUser')
	return {
		isLoaded: ctx.isLoaded,
		isSignedIn: ctx.isSignedIn,
		user: ctx.user,
	}
}

/** Reactive SolidJS active organization and switcher (`useOrganization()`). */
export function useOrganization() {
	const ctx = useRequiredAuthContext('useOrganization')
	return {
		isLoaded: ctx.isLoaded,
		organization: ctx.organization,
		organizations: ctx.organizations,
		membershipRole: ctx.orgRole,
		setActive: ctx.setActiveOrganization,
	}
}

export interface SignedInProps {
	fallback?: JSX.Element
	children: JSX.Element | ((auth: ReturnType<typeof useAuth>) => JSX.Element)
}

/** Renders children reactively only when loaded and authenticated (`<SignedIn />`). */
export function SignedIn(props: SignedInProps): JSX.Element {
	const auth = useAuth()
	return (() => {
		if (auth.isLoaded() && auth.isSignedIn()) {
			return typeof props.children === 'function' ? props.children(auth) : props.children
		}
		return props.fallback
	}) as unknown as JSX.Element
}

export interface SignedOutProps {
	children: JSX.Element
}

/** Renders children reactively when loaded and unauthenticated (`<SignedOut />`). */
export function SignedOut(props: SignedOutProps): JSX.Element {
	const auth = useAuth()
	return (() =>
		auth.isLoaded() && !auth.isSignedIn() ? props.children : undefined) as unknown as JSX.Element
}

export type SignInProps = Omit<SylphxSignInProps, 'next' | 'search'> & {
	next?: string | undefined
	search?: string | undefined
}

function defaultSearchString(): string {
	return typeof window !== 'undefined' ? window.location.search : ''
}

/** Drop-in Clerk-grade `<SignIn />` SolidJS component (SSR-safe, zero React). */
export function SignIn(props: SignInProps) {
	const ctx = useContext(AuthContext)
	const resolvedAppearance = props.appearance ?? ctx?.appearance
	return (
		<SylphxSignIn
			{...props}
			next={props.next ?? '/'}
			search={props.search ?? defaultSearchString()}
			routePrefix={props.routePrefix ?? ctx?.routePrefix ?? '/auth'}
			{...(resolvedAppearance !== undefined ? { appearance: resolvedAppearance } : {})}
		/>
	)
}

/** Drop-in Clerk-grade `<SignUp />` SolidJS component (SSR-safe, zero React). */
export function SignUp(props: SignInProps) {
	const ctx = useContext(AuthContext)
	const resolvedAppearance = props.appearance ?? ctx?.appearance
	return (
		<SylphxSignIn
			title="Create your account"
			description="Sign up to continue."
			{...props}
			next={props.next ?? '/'}
			search={props.search ?? defaultSearchString()}
			routePrefix={props.routePrefix ?? ctx?.routePrefix ?? '/auth'}
			{...(resolvedAppearance !== undefined ? { appearance: resolvedAppearance } : {})}
		/>
	)
}

export interface UserButtonProps {
	showName?: boolean | undefined
	profileUrl?: string | undefined
	signInUrl?: string | undefined
	afterSignOutUrl?: string | undefined
	appearance?: SignInAppearance | undefined
}

function userInitials(user: AuthUser): string {
	const source = user.name || user.firstName || user.email || 'U'
	const parts = source
		.trim()
		.split(/[\s@._-]+/)
		.filter(Boolean)
	if (parts.length >= 2) {
		return `${parts[0]?.[0] ?? ''}${parts[1]?.[0] ?? ''}`.toUpperCase()
	}
	return source.slice(0, 2).toUpperCase()
}

function appearanceStyleAttr(appearance?: SignInAppearance): Record<string, string> | undefined {
	if (!appearance?.tokens) return undefined
	const entries = Object.entries(appearance.tokens).filter(([, v]) => v !== undefined) as [
		string,
		string,
	][]
	return entries.length > 0 ? Object.fromEntries(entries) : undefined
}

/** Drop-in accessible `<UserButton />` menu with avatar initials, profile link, and sign-out action. */
export function UserButton(props: UserButtonProps) {
	const ctx = useRequiredAuthContext('UserButton')
	const [open, setOpen] = createSignal(false)
	const [signingOut, setSigningOut] = createSignal(false)
	let containerRef: HTMLDivElement | undefined

	onMount(() => {
		if (typeof document === 'undefined') return
		const handlePointerDown = (event: PointerEvent) => {
			if (!open() || !containerRef) return
			if (!containerRef.contains(event.target as Node)) {
				setOpen(false)
			}
		}
		const handleKeyDown = (event: KeyboardEvent) => {
			if (event.key === 'Escape' && open()) setOpen(false)
		}
		document.addEventListener('pointerdown', handlePointerDown)
		document.addEventListener('keydown', handleKeyDown)
		onCleanup(() => {
			document.removeEventListener('pointerdown', handlePointerDown)
			document.removeEventListener('keydown', handleKeyDown)
		})
	})

	const appearance = () => props.appearance ?? ctx.appearance
	const panelStyle = () => appearanceStyleAttr(appearance())
	const profileHref = () => props.profileUrl ?? ctx.profileUrl

	const handleSignOut = async () => {
		setSigningOut(true)
		setOpen(false)
		try {
			await ctx.signOut(
				props.afterSignOutUrl !== undefined ? { redirectTo: props.afterSignOutUrl } : undefined,
			)
		} finally {
			setSigningOut(false)
		}
	}

	return (
		<div ref={containerRef} class="auth-user-button" style={panelStyle()}>
			<Show
				when={ctx.user()}
				fallback={
					<a class="auth-user-signin-link" href={props.signInUrl ?? ctx.signInUrl}>
						Sign in
					</a>
				}
			>
				{(activeUser) => (
					<>
						<button
							type="button"
							class="auth-user-trigger"
							aria-haspopup="menu"
							aria-expanded={open()}
							aria-label={activeUser().name ?? activeUser().email ?? 'User menu'}
							onClick={() => setOpen((prev) => !prev)}
						>
							<Show
								when={activeUser().avatarUrl}
								fallback={
									<span class="auth-user-avatar" aria-hidden="true">
										{userInitials(activeUser())}
									</span>
								}
							>
								{(url) => (
									<img
										class="auth-user-avatar-img"
										src={url()}
										alt={activeUser().name ?? 'User avatar'}
									/>
								)}
							</Show>
							<Show when={props.showName}>
								<span class="auth-user-name">{activeUser().name ?? activeUser().email}</span>
							</Show>
						</button>
						<Show when={open()}>
							<div class="auth-user-menu" role="menu">
								<div class="auth-user-menu-header">
									<Show when={activeUser().name}>
										{(name) => <strong class="auth-user-menu-name">{name()}</strong>}
									</Show>
									<Show when={activeUser().email}>
										{(email) => <span class="auth-user-menu-email">{email()}</span>}
									</Show>
								</div>
								<Show when={profileHref()}>
									{(href) => (
										<a
											role="menuitem"
											class="auth-user-menu-item"
											href={href()}
											onClick={() => setOpen(false)}
										>
											Manage account
										</a>
									)}
								</Show>
								<button
									type="button"
									role="menuitem"
									class="auth-user-menu-item auth-user-menu-signout"
									disabled={signingOut()}
									onClick={() => void handleSignOut()}
								>
									{signingOut() ? 'Signing out…' : 'Sign out'}
								</button>
							</div>
						</Show>
					</>
				)}
			</Show>
		</div>
	)
}

export interface OrgSwitcherProps {
	hidePersonal?: boolean | undefined
	personalLabel?: string | undefined
	afterSwitch?: ((organizationId: string | null) => void) | undefined
	appearance?: SignInAppearance | undefined
}

/** Drop-in accessible `<OrgSwitcher />` component backed by `useOrganization()`. */
export function OrgSwitcher(props: OrgSwitcherProps) {
	const org = useOrganization()
	const ctx = useRequiredAuthContext('OrgSwitcher')
	const [open, setOpen] = createSignal(false)
	const [switching, setSwitching] = createSignal(false)
	let containerRef: HTMLDivElement | undefined

	onMount(() => {
		if (typeof document === 'undefined') return
		const handlePointerDown = (event: PointerEvent) => {
			if (!open() || !containerRef) return
			if (!containerRef.contains(event.target as Node)) {
				setOpen(false)
			}
		}
		const handleKeyDown = (event: KeyboardEvent) => {
			if (event.key === 'Escape' && open()) setOpen(false)
		}
		document.addEventListener('pointerdown', handlePointerDown)
		document.addEventListener('keydown', handleKeyDown)
		onCleanup(() => {
			document.removeEventListener('pointerdown', handlePointerDown)
			document.removeEventListener('keydown', handleKeyDown)
		})
	})

	const appearance = () => props.appearance ?? ctx.appearance
	const personalLabel = () => props.personalLabel ?? 'Personal workspace'
	const activeLabel = () => org.organization()?.name ?? personalLabel()

	const choose = async (organizationId: string | null) => {
		setSwitching(true)
		try {
			await org.setActive(organizationId)
			setOpen(false)
			props.afterSwitch?.(organizationId)
		} finally {
			setSwitching(false)
		}
	}

	return (
		<div ref={containerRef} class="auth-org-switcher" style={appearanceStyleAttr(appearance())}>
			<button
				type="button"
				class="auth-org-trigger"
				aria-haspopup="listbox"
				aria-expanded={open()}
				disabled={switching()}
				onClick={() => setOpen((prev) => !prev)}
			>
				<span class="auth-org-badge" aria-hidden="true">
					{activeLabel().slice(0, 1).toUpperCase()}
				</span>
				<span class="auth-org-label">{activeLabel()}</span>
				<span class="auth-org-caret" aria-hidden="true">
					▾
				</span>
			</button>
			<Show when={open()}>
				<div class="auth-org-menu" role="listbox" aria-label="Organizations">
					<Show when={!props.hidePersonal}>
						<button
							type="button"
							role="option"
							aria-selected={org.organization() === null}
							class="auth-org-option"
							onClick={() => void choose(null)}
						>
							<span>{personalLabel()}</span>
							<Show when={org.organization() === null}>
								<span aria-hidden="true">✓</span>
							</Show>
						</button>
					</Show>
					{org.organizations().map((item) => {
						const isActive = () => org.organization()?.id === item.id
						return (
							<button
								type="button"
								role="option"
								aria-selected={isActive()}
								class="auth-org-option"
								onClick={() => void choose(item.id)}
							>
								<span>{item.name}</span>
								<Show when={isActive()}>
									<span aria-hidden="true">✓</span>
								</Show>
							</button>
						)
					})}
				</div>
			</Show>
		</div>
	)
}

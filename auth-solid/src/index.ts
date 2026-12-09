export {
	type AuthContextValue,
	type AuthOrganization,
	type AuthSessionPayload,
	type AuthUser,
	OrgSwitcher,
	type OrgSwitcherProps,
	SignedIn,
	type SignedInProps,
	SignedOut,
	type SignedOutProps,
	SignIn,
	type SignInProps,
	SignUp,
	SylphxAuthProvider,
	type SylphxAuthProviderProps,
	UserButton,
	type UserButtonProps,
	useAuth,
	useOrganization,
	useUser,
} from './context.js'
export { matchAuthLocale, resolveAuthLocale } from './locale.js'
export {
	AUTH_LOCALES,
	type AuthLocale,
	catalogs as signInMessages,
	localeNames,
	resolveSignInMessages,
	type SignInMessages,
	type SignInMessagesOverride,
} from './messages.js'
export { SylphxPasskeyEnroll, type SylphxPasskeyEnrollProps } from './passkey-enroll.js'
export {
	type AuthJwk,
	type AuthJwks,
	type AuthRequestSource,
	AuthSessionError,
	type AuthVerifyErrorCode,
	extractSessionToken,
	getAuthSession,
	type RequireAuthOptions,
	requireAuth,
	type VerifiedAuthSession,
	type VerifySessionOptions,
	verifySessionToken,
} from './server.js'
export {
	type SignInAppearance,
	type SignInClass,
	type SignInToken,
	SylphxSignIn,
	type SylphxSignInProps,
} from './sign-in.js'
export {
	createSignInController,
	type SignInControllerOptions,
	type SignInErrorCode,
	type SignInStep,
} from './sign-in-controller.js'

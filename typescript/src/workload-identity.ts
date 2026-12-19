// Workload identity & single-credential resolution for `@sylphx/sdk`.
// Zero top-level Node-only imports so browsers, Edge runtimes, Bun, and Node all bundle cleanly.

const DEFAULT_SPIFFE_SOCKET = '/spiffe-workload-api/spire-agent.sock'
const WORKLOAD_TOKEN_AUDIENCE = 'sylphx-access-workload'
const TOKEN_REFRESH_SKEW_MS = 60_000

export interface ParsedSecretUrl {
	readonly apiKey: string
	readonly baseUrl?: string
}

/**
 * Parses `SYLPHX_SECRET_URL` (`sylphx://<key>@<host>`, `https://<key>@<host>`,
 * or a bare `sylphx_sk_...` / `sylphx_pk_...` token) into `{ apiKey, baseUrl }`.
 */
export function parseSylphxSecretUrl(raw: string | undefined): ParsedSecretUrl | undefined {
	if (raw === undefined) return undefined
	const trimmed = raw.trim()
	if (trimmed === '') return undefined
	if (!trimmed.includes('://')) {
		return { apiKey: trimmed }
	}
	try {
		const normalized = trimmed.startsWith('sylphx://')
			? `https://${trimmed.slice('sylphx://'.length)}`
			: trimmed
		const parsed = new URL(normalized)
		const user = decodeURIComponent(parsed.username)
		const pass = decodeURIComponent(parsed.password)
		const apiKey = user !== '' ? user : pass
		if (apiKey === '') return undefined
		const host = parsed.host
		const protocol = parsed.protocol === 'http:' ? 'http:' : 'https:'
		return {
			apiKey,
			...(host !== '' ? { baseUrl: `${protocol}//${host}` } : {}),
		}
	} catch {
		return undefined
	}
}

/**
 * Infers the canonical environment resource path (`orgs/{org}/projects/{project}/envs/{env}`)
 * from runtime environment variables when no explicit `env` target was supplied.
 */
export function inferEnvironmentFromEnv(
	env: Record<string, string | undefined>,
): string | undefined {
	const direct = env.SYLPHX_ENVIRONMENT?.trim()
	if (direct && /^orgs\/[^/]+\/projects\/[^/]+\/envs\/[^/]+$/.test(direct)) {
		return direct
	}
	const org = (env.SYLPHX_ORG_ID ?? env.SYLPHX_ORG_SLUG)?.trim()
	const project = (env.SYLPHX_PROJECT_ID ?? env.SYLPHX_PROJECT_UID)?.trim()
	const environment = (
		env.SYLPHX_ENVIRONMENT_ID ??
		env.SYLPHX_ENVIRONMENT_UID ??
		(env.SYLPHX_ENV?.startsWith('env_') ? env.SYLPHX_ENV : undefined)
	)?.trim()
	if (org && project && environment) {
		return `orgs/${org}/projects/${project}/envs/${environment}`
	}
	return undefined
}

export interface WorkloadExchangeResult {
	readonly apiKey: string
	readonly environment?: string
	readonly expiresAtMs: number
}

interface WorkloadTokenResponse {
	readonly api_key?: string
	readonly environment?: string
	readonly expires_at?: string
}

function encodeProtobufString(fieldNumber: number, value: string): Uint8Array {
	const data = new TextEncoder().encode(value)
	const tag = (fieldNumber << 3) | 2
	const lenBytes: number[] = []
	let len = data.length
	while (len >= 0x80) {
		lenBytes.push((len & 0x7f) | 0x80)
		len >>>= 7
	}
	lenBytes.push(len)
	const out = new Uint8Array(1 + lenBytes.length + data.length)
	out[0] = tag
	out.set(lenBytes, 1)
	out.set(data, 1 + lenBytes.length)
	return out
}

function decodeVarint(buf: Uint8Array, offset: number): [number, number] {
	let value = 0
	let shift = 0
	let pos = offset
	while (pos < buf.length) {
		const b = buf[pos++] ?? 0
		value |= (b & 0x7f) << shift
		if ((b & 0x80) === 0) return [value, pos]
		shift += 7
	}
	return [value, pos]
}

function decodeFirstJwtSvidFromGrpc(frame: Uint8Array): string | undefined {
	if (frame.length < 5) return undefined
	const msgLen =
		((frame[1] ?? 0) << 24) | ((frame[2] ?? 0) << 16) | ((frame[3] ?? 0) << 8) | (frame[4] ?? 0)
	const body = frame.subarray(5, 5 + msgLen)
	let pos = 0
	while (pos < body.length) {
		const [tag, afterTag] = decodeVarint(body, pos)
		pos = afterTag
		const field = tag >>> 3
		const wire = tag & 7
		if (wire === 2) {
			const [len, afterLen] = decodeVarint(body, pos)
			const slice = body.subarray(afterLen, afterLen + len)
			pos = afterLen + len
			if (field === 1) {
				// JWTSVID message: field 2 is the compact JWT `svid`.
				let sub = 0
				while (sub < slice.length) {
					const [subTag, afterSubTag] = decodeVarint(slice, sub)
					sub = afterSubTag
					const subField = subTag >>> 3
					const subWire = subTag & 7
					if (subWire === 2) {
						const [subLen, afterSubLen] = decodeVarint(slice, sub)
						const subSlice = slice.subarray(afterSubLen, afterSubLen + subLen)
						sub = afterSubLen + subLen
						if (subField === 2) {
							return new TextDecoder().decode(subSlice)
						}
					} else if (subWire === 0) {
						const [, next] = decodeVarint(slice, sub)
						sub = next
					} else {
						break
					}
				}
			}
		} else if (wire === 0) {
			const [, next] = decodeVarint(body, pos)
			pos = next
		} else {
			break
		}
	}
	return undefined
}

// Keep the optional Node transport independent of ambient Node types.
interface SpiffeFs {
	existsSync(path: string): boolean
}

interface SpiffeNet {
	connect(path: string): unknown
}

interface SpiffeHttp2 {
	connect(
		authority: string,
		options: { createConnection: () => unknown },
	): {
		destroy(): void
		close(): void
		on(event: 'error', listener: () => void): void
		request(headers: Record<string, string>): {
			on(event: 'data', listener: (chunk: Uint8Array) => void): void
			on(event: 'error' | 'end', listener: () => void): void
			end(frame: Uint8Array): void
		}
	}
}

async function fetchSpiffeJwtSvid(socketPath: string): Promise<string | undefined> {
	const normalized = socketPath.replace(/^unix:\/\//, '').replace(/^unix:/, '')
	let fs: SpiffeFs
	let http2: SpiffeHttp2
	let net: SpiffeNet
	try {
		const fsName = 'node:fs'
		const h2Name = 'node:http2'
		const netName = 'node:net'
		fs = (await import(/* @vite-ignore */ fsName)) as SpiffeFs
		if (!fs.existsSync(normalized)) return undefined
		http2 = (await import(/* @vite-ignore */ h2Name)) as SpiffeHttp2
		net = (await import(/* @vite-ignore */ netName)) as SpiffeNet
	} catch {
		return undefined
	}

	const payload = encodeProtobufString(1, WORKLOAD_TOKEN_AUDIENCE)
	const frame = new Uint8Array(5 + payload.length)
	frame[0] = 0
	frame[1] = (payload.length >>> 24) & 0xff
	frame[2] = (payload.length >>> 16) & 0xff
	frame[3] = (payload.length >>> 8) & 0xff
	frame[4] = payload.length & 0xff
	frame.set(payload, 5)

	return await new Promise<string | undefined>((resolve) => {
		const session = http2.connect('http://localhost', {
			createConnection: () => net.connect(normalized),
		})
		const timer = setTimeout(() => {
			session.destroy()
			resolve(undefined)
		}, 3_000)
		session.on('error', () => {
			clearTimeout(timer)
			session.destroy()
			resolve(undefined)
		})
		const req = session.request({
			':method': 'POST',
			':path': '/SpiffeWorkloadAPI/FetchJWTSVID',
			'content-type': 'application/grpc',
			te: 'trailers',
			'workload.spiffe.io': 'true',
		})
		const chunks: Uint8Array[] = []
		req.on('data', (chunk: Uint8Array) => chunks.push(chunk))
		req.on('error', () => {
			clearTimeout(timer)
			session.close()
			resolve(undefined)
		})
		req.on('end', () => {
			clearTimeout(timer)
			session.close()
			const total = chunks.reduce((n, c) => n + c.length, 0)
			const merged = new Uint8Array(total)
			let offset = 0
			for (const c of chunks) {
				merged.set(c, offset)
				offset += c.length
			}
			resolve(decodeFirstJwtSvidFromGrpc(merged))
		})
		req.end(frame)
	})
}

export class WorkloadIdentityProvider {
	private cached: WorkloadExchangeResult | undefined
	private inflight: Promise<WorkloadExchangeResult | undefined> | undefined
	private readonly socketPath: string
	private readonly services: readonly string[]

	constructor(
		private readonly baseUrl: string,
		private readonly fetchImpl: (input: URL, init: RequestInit) => Promise<Response>,
		env: Record<string, string | undefined>,
		services?: readonly string[],
	) {
		this.socketPath =
			env.SPIFFE_WORKLOAD_API_SOCKET?.trim() ||
			env.SPIFFE_ENDPOINT_SOCKET?.trim() ||
			DEFAULT_SPIFFE_SOCKET
		const fromEnv = env.SYLPHX_WORKLOAD_SERVICES?.split(',')
			.map((s) => s.trim())
			.filter(Boolean)
		this.services = services ?? fromEnv ?? []
	}

	get environment(): string | undefined {
		return this.cached?.environment
	}

	async resolve(): Promise<WorkloadExchangeResult | undefined> {
		if (this.cached && Date.now() + TOKEN_REFRESH_SKEW_MS < this.cached.expiresAtMs) {
			return this.cached
		}
		if (!this.inflight) {
			this.inflight = this.exchange().finally(() => {
				this.inflight = undefined
			})
		}
		return await this.inflight
	}

	private async exchange(): Promise<WorkloadExchangeResult | undefined> {
		const svid = await fetchSpiffeJwtSvid(this.socketPath)
		if (!svid) return undefined
		const res = await this.fetchImpl(new URL(`${this.baseUrl}/v1/access/workload/token`), {
			method: 'POST',
			headers: {
				accept: 'application/json',
				'content-type': 'application/json',
				authorization: `Bearer ${svid}`,
			},
			body: JSON.stringify({ services: this.services }),
		})
		if (!res.ok) return undefined
		const json = (await res.json()) as WorkloadTokenResponse
		if (!json.api_key) return undefined
		const parsedExpiry = json.expires_at ? Date.parse(json.expires_at) : Number.NaN
		const expiresAtMs = Number.isFinite(parsedExpiry) ? parsedExpiry : Date.now() + 10 * 60_000
		this.cached = {
			apiKey: json.api_key,
			...(json.environment ? { environment: json.environment } : {}),
			expiresAtMs,
		}
		return this.cached
	}
}

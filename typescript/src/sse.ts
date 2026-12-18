/** Frame-local IDs: ephemeral agent deltas must never inherit a durable cursor. */
export interface SseFrame {
	event: string
	id: string | undefined
	data: string
}

/** Scan each byte once. CR/LF cannot occur inside a UTF-8 code point, so
 * complete lines decode directly from views; only split lines need fragments. */
export class SseParser {
	private readonly decoder = new TextDecoder('utf-8', { ignoreBOM: true })
	private readonly fragments: string[] = []
	private readonly data: string[] = []
	private event = ''
	private id: string | undefined
	private first = true
	private skipLF = false;

	*push(bytes: Uint8Array): Generator<SseFrame> {
		let start = 0
		for (let i = 0; i < bytes.length; i++) {
			const byte = bytes[i]
			if (this.skipLF) {
				this.skipLF = false
				if (byte === 10) {
					start = i + 1
					continue
				}
			}
			if (byte !== 10 && byte !== 13) continue
			this.skipLF = byte === 13
			let line = this.decoder.decode(bytes.subarray(start, i))
			start = i + 1
			if (this.fragments.length) {
				this.fragments.push(line)
				line = this.fragments.join('')
				this.fragments.length = 0
			}
			if (this.first) {
				this.first = false
				if (line.charCodeAt(0) === 0xfeff) line = line.slice(1)
			}
			if (!line) {
				if (this.data.length) yield { event: this.event, id: this.id, data: this.data.join('\n') }
				this.event = ''
				this.id = undefined
				this.data.length = 0
				continue
			}
			const colon = line.indexOf(':')
			if (colon === 0) continue
			const field = colon < 0 ? line : line.slice(0, colon)
			const value = colon < 0 ? '' : line.slice(colon + (line[colon + 1] === ' ' ? 2 : 1))
			if (field === 'event') this.event = value
			else if (field === 'id' && !value.includes('\0')) this.id = value
			else if (field === 'data') this.data.push(value)
		}
		if (start < bytes.length) {
			this.fragments.push(this.decoder.decode(bytes.subarray(start), { stream: true }))
		}
	}
}

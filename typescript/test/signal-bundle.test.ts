import { expect, test } from 'bun:test'
import { readdir, readFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'

const source = new URL('../src/', import.meta.url)
const bundledEntries = ['signal.ts', 'sign-in.ts']
const forbidden = 'api.sylphx.com'

test('no upstream hostname in Signal browser sources or distributable browser bundles', async () => {
	const files = await readdir(new URL('signal/', source), { recursive: true })
	for (const file of files.filter((name) => /\.tsx?$/.test(name))) {
		expect(await readFile(new URL('signal/' + file, source), 'utf8'), file).not.toContain(forbidden)
	}
	const { outputs } = await Bun.build({
		entrypoints: bundledEntries.map((path) => fileURLToPath(new URL(path, source))),
		target: 'browser',
		external: ['react'],
	})
	expect(outputs).toHaveLength(bundledEntries.length)
	for (const bundle of outputs) {
		expect(await bundle.text(), bundle.path).not.toContain(forbidden)
	}
})

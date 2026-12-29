// Просмотр назад в регулярных выражениях есть только с Safari 16.4 (macOS
// 13.3), а Clipwire обещает macOS 13. Такое выражение — ошибка разбора всего
// скрипта, и не открылось бы ни одно окно.
import { strict as assert } from 'node:assert'
import { readdirSync, readFileSync, statSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const LOOKBEHIND = /\(\?<[=!]/

function* files(dir: string): Generator<string> {
  for (const name of readdirSync(dir)) {
    const path = `${dir}/${name}`
    if (statSync(path).isDirectory()) yield* files(path)
    else if (/\.(?:js|mjs|ts|svelte)$/.test(name) && !/\.(?:test|d)\.ts$/.test(name)) yield path
  }
}

const root = fileURLToPath(new URL('../..', import.meta.url))
const bad: string[] = []
// Разбор дат тянет чужие выражения: их проверять тоже.
for (const dir of ['src', 'node_modules/chrono-node/dist/esm']) {
  for (const f of files(root + dir)) if (LOOKBEHIND.test(readFileSync(f, 'utf8'))) bad.push(f)
}
assert.deepEqual(bad, [], 'просмотр назад сломает Clipwire на macOS 13.0–13.2')
console.log('webkit: просмотра назад нет')

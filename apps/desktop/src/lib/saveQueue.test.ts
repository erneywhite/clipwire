// Очередь сохранений настроек. Запуск: node src/lib/saveQueue.test.ts.
import { strict as assert } from 'node:assert'
const { saveQueue } = (await import('./saveQueue' + '.ts')) as typeof import('./saveQueue')

interface S {
  name: string
  sound: boolean
  size: number
}
let disk: S = { name: 'старое', sound: false, size: 1 }
let shown = {} as S
let release: (() => void)[] = []
const q = saveQueue<S>({
  async write(all) {
    await new Promise<void>((r) => release.push(r))
    if (all.size < 0) throw new Error('нельзя')
    disk = all
  },
  read: async () => disk,
  show: (all) => (shown = all),
})
const tick = () => new Promise((r) => setTimeout(r))
const next = async () => {
  await tick()
  release.shift()!()
  await tick()
}

q.loaded(disk)
// Вторая правка до ответа на первую её не откатывает и видна сразу.
const a = q.save({ name: 'новое' })
const b = q.save({ sound: true })
assert.deepEqual(shown, { name: 'новое', sound: true, size: 1 })
await tick()
assert.equal(release.length, 1, 'запись одна')
await next()
await a
assert.deepEqual(disk, { name: 'новое', sound: false, size: 1 })
// Событие о сохранении первой не прячет вторую.
q.loaded({ ...disk })
assert.equal(shown.sound, true)
await next()
await b
assert.deepEqual(disk, { name: 'новое', sound: true, size: 1 })

// Отказ: показано то, что на диске, а следующая правка проходит.
const bad = q.save({ size: -1 })
const good = q.save({ name: 'ещё' })
const failed = assert.rejects(bad, /нельзя/)
await next()
await failed
assert.deepEqual(shown, { name: 'ещё', sound: true, size: 1 })
await next()
await good
assert.deepEqual(disk, { name: 'ещё', sound: true, size: 1 })
console.log('saveQueue: всё прошло')

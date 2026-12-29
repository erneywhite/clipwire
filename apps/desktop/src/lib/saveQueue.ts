// Сохранение настроек по одному. Окно отдаёт Rust весь объект настроек, и
// вторая правка, собранная до ответа на первую, вернула бы прежнее значение.

export interface SaveQueue<S> {
  /** Настройки сохранили: показать это же, поверх — ещё не дошедшие правки. */
  loaded(saved: S): void
  /** Применить правку сразу и сохранить следом за предыдущими. Ошибку пробрасывает. */
  save(patch: Partial<S>): Promise<void>
}

export function saveQueue<S extends object>(io: {
  write(all: S): Promise<void>
  read(): Promise<S>
  show(all: S): void
}): SaveQueue<S> {
  let saved: S | null = null
  let waiting: Partial<S>[] = []
  let last: Promise<unknown> = Promise.resolve()

  const show = () => saved && io.show(Object.assign({}, saved, ...waiting))

  async function write(patch: Partial<S>) {
    try {
      const all = { ...saved!, ...patch }
      await io.write(all)
      saved = all
    } catch (e) {
      // Rust мог сохранить часть или откатить: спросить, что на самом деле.
      saved = await io.read().catch(() => saved)
      throw e
    } finally {
      waiting = waiting.filter((p) => p !== patch)
      show()
    }
  }

  return {
    loaded(all) {
      saved = all
      show()
    },
    save(patch) {
      if (!saved) return Promise.resolve()
      waiting.push(patch)
      show()
      const done = last.then(() => write(patch))
      last = done.catch(() => {})
      return done
    },
  }
}

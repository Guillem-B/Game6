- `host::mapped` coalescido via `MAP_PENDING` (`AtomicBool`) + `host::flush_mapped(device, target_queue)` com `target_queue.Wait(&a.fence, a.value)?` (sem `WaitForSingleObject` por textura).
- `flush_mapped(&self.device, &self.queue)` inserido antes dos `ExecuteCommandLists` da fila principal em `crates/victory-gpu/src/host.rs`.
- `draw.rs` verificado: `windows()` padrão `false` (`VICTORY_INDIRECT_WINDOW=1`), `batches()` padrão `1` (`VICTORY_INDIRECT_BATCH=0|2`).

## Etapa 13C (safecopy fallback em `read_plain`)
- `crates/victory-gpu/src/host.rs`: `read_plain` tenta `crate::safecopy::copy(dst, src, len)` quando `safecopy::on()` é `true` e só cai para `ReadProcessMemory` se `safecopy::copy` falhar (ou `safecopy::on()` for `false`).
- `cargo check --locked --release -p victory`: OK (9.96s).

## Etapa 14C (otimizações sem alterar semântica)
- `host::read_plain`: retorna `false` direto quando `safecopy::on()` e `safecopy::copy` falha (sem `ReadProcessMemory`).
- `shadow.rs`: `Shadow::take` (`whole`) faz bulk `host::copy_mapped` no bloco contíguo; `copy_stale` reusa `runs`/`again_at` via `thread_local!`.
- `draw.rs`: `memory_ready` e `tables` reutilizam buffers `thread_local!` (`addresses`/`constants`/`written` e `selected`); `cargo check --locked --release -p victory` OK (10.90s).

## Etapa 15A (`copy_stale` $O(|\text{written}|)$)
- `shadow.rs`: adicionado `copied_unseen: AtomicUsize` (atualizado via `set_copied_at`); em `copy_stale`, quando `unseen == 0`, retorna `0` imediato se `written` vazio (preservando `ranged` se `watch::light()`) ou itera só em `written` no intervalo `[from / PAGE, last]`.
- `cargo check --locked --release -p victory`: OK (9.92s).

## Etapa 16 (cortes seguros ETW)
- `descriptor/host.rs`: `keep_inner` libera fast-path `kept_raw.load(Acquire) == want` (`want != 0`) para todo `index` e grava `*slot` antes de `kept_raw.store(want, Release)`; adicionado `mirror_only` sem `view_at` no fast-path (usado em `draw.rs:2687, 2720`).
- `draw.rs` + `shadow.rs`: `prepare_with` cacheia `vertex_shadows`/`index_shadow`, `p.slots`, `shadow::buffers_changed()` e `list.epoch()` para pular `find_any`/`IASetVertexBuffers`/`IASetIndexBuffer` quando limpo.
- `cargo check --locked --release -p victory`: OK (10.12s).

## Etapa 17 (cache/dirty-skip em dois níveis em `State::bind`)
- `descriptor.rs`: adicionado `VIEWS_EPOCH: AtomicU64` + `views_epoch()` incrementado em `record`, `copy_simple` e `forget`.
- `draw.rs`: deduplicação e gerações (`tables_gen`, `consts_gen`) em `State` (`set_table`/`set_view`/`set_constants`), invalidação em `reset`/`tables_done`/`replay`/`external_compute`/`set_pipeline`/`set_heaps`, fast-path Nível 1 e Nível 2 em `State::bind`, e contadores `bind_skip_hits`/`tables_skip_hits` em `indirect profile per frame`.
- `cargo check --locked --release -p victory`: OK.

## Etapa 18A (`host.rs` + `resource.rs` + leitura `ListViews`)
- `host.rs`: `Batch::fill` despacha para `wide_each` com `wide_fills() && (fills.len() >= 96 || total_bytes >= 64 * 1024)`; `Batch::flush_all` usa `wide_refresh() && (refreshes.len() >= 4 || total_bytes >= 64 * 1024)` (em `beside` e no dispatch paralelo).
- `resource.rs`: `PLACED_TEXTURES` trocado para `RwLock<HashMap<(u64, [u32; 14]), usize, BuildHasherDefault<AddressHash>>>`; `texture_at` usa `.read()` no fast-path e `.write()` (com double-check) só no miss/inserção.
- `cargo check --locked --release -p victory`: OK (10.08s).

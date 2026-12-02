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

## Etapa 17 (cache/dirty-skip em dois níveis em `State::bind`) — NÃO ATIVA NA ÁRVORE ATUAL
- **Estado no `git log`:** perda acidental — nenhum commit no repositório (incluindo `--all` e objetos inalcançáveis via `git fsck`) introduziu ou reverteu `VIEWS_EPOCH` em `descriptor.rs` ou `tables_gen`/`consts_gen`/`bind_skip_hits` em `draw.rs`. Apenas este arquivo (`CONTEXTO-AGY.md`) em `988b0aee` (*"Sync local state"*) cita a Etapa 17; `descriptor.rs` não foi modificado em `988b0aee`, e o `git reflog` registra 6 `reset` consecutivos para `988b0aee`.

## Etapa 18A (`host.rs` + `resource.rs` + leitura `ListViews`)
- `host.rs`: `Batch::fill` despacha para `wide_each` com `wide_fills() && (fills.len() >= 96 || total_bytes >= 64 * 1024)`; `Batch::flush_all` usa `wide_refresh() && (refreshes.len() >= 4 || total_bytes >= 64 * 1024)` (em `beside` e no dispatch paralelo).
- `resource.rs`: `PLACED_TEXTURES` trocado para `RwLock<HashMap<(u64, [u32; 14]), usize, BuildHasherDefault<AddressHash>>>`; `texture_at` usa `.read()` no fast-path e `.write()` (com double-check) só no miss/inserção.
- `cargo check --locked --release -p victory`: OK (10.08s).

## Etapa 18B.1 (`mimalloc` global allocator)
- `apps/victory/Cargo.toml`: `mimalloc` (`0.1.52`, via `victory-hle/mimalloc`) ativo por padrão (`default = ["mimalloc"]`).
- `crates/victory-gpu/src/copystat.rs`: sob `diagnostics`, o alocador global `Counting` (`HEAP`) envolve `mimalloc::MiMalloc` (`UNDERLYING`) quando a feature `mimalloc` está ativa.

## Etapa 19.1 (`VICTORY_SEND_BAR` + `VICTORY_FIDELITYFX_DIR`)
- `crates/victory-gpu/src/host/send.rs`: `VICTORY_SEND_BAR` desligado por padrão (só ativa com `VICTORY_SEND_BAR=1`).
- `scripts/play.ps1`: `VICTORY_FIDELITYFX_DIR` preservado na lista `$paths` para não ser limpo entre execuções.

## Etapa 19.2 (`VICTORY_VMEM_ALIGN4` / `align4`)
- `crates/victory-shader/src/emit/lower.rs`: `vmem_align4()` (ativo por padrão, desabilitável com `VICTORY_VMEM_ALIGN4=0`) aplica `align4` em loads/offsets escalares e vetoriais.
- `crates/victory-gpu/src/shader_cache.rs`: `"VICTORY_VMEM_ALIGN4"` incluído na chave do cache de shaders.

## Etapa 19.3 (parcial: `Layout::configure_render_xor`)
- `crates/victory-formats/src/texture.rs`: `Layout::configure_render_xor(&mut self, config: RenderPipeConfig)` implementado.
- `crates/victory-gpu/src/resource.rs`: conectado via `plane.layout.configure_render_xor(pipe_config)`.

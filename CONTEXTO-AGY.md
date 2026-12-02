# CONTEXTO-AGY — Estado Real do Repositório (`Game6` / `VIctory-Belobug`)

**Última atualização:** `2026-12-02` (sincronizado com `plano_de_implementacao_game6_revisado_etapas_18b_a_23.md` no Drive + resultados das rodadas **21B.1** e **21B.2-flags**)
**Hardware de referência:** AMD Ryzen 7 5700X3D + AMD RX 9070 XT (RDNA 4, 16 GB VRAM, `wave64` nativo)
**Backend:** D3D12 + FidelityFX FSR 4.1.2 (`-Fsr4K quality -Tuned -Build release`, `RUSTFLAGS="-C target-cpu=znver3"`)

---

## Regra de Ouro Anti-Warmup
- **NÃO alterar `crates/victory-shader` nem a chave de `shader_cache.rs`** durante os cortes de CPU/RAM em `victory-gpu`.
- Um bisect binário comprovou que alterações experimentais em `victory-shader` (`without_early_outs`, `constant_trip_loop`, `sample_mask`, `align4/widen`) causaram regressão de 10× na GPU (`2,7 FPS` / `350+ ms` GPU busy). `crates/victory-shader` foi revertido para o HEAD limpo (`8ed9b0c3`), preservando o cache v1 aquecido (`0 being made`, `0.0 ms on the GPU`).

---

## Já Efetivado na Árvore
- **Etapas 13C a 16 e 18A:** `MAP_PENDING`/`flush_mapped`, `read_plain` com `safecopy` sem fallback para `ReadProcessMemory`, `copied_unseen` em `shadow.rs`, `kept_raw`/`mirror_only` em `descriptor/host.rs`, cache de vertex/index buffers em `prepare_with` (`draw.rs`), `wide_each` por `total_bytes >= 64 KiB` (`host.rs`), `PLACED_TEXTURES` em `RwLock` (`resource.rs`).
- **18B-Corretude (parcial):** saves assíncronos em `crates/victory-hle/src/modules/xgamesave.rs` (`8ed9b0c3`).
- **19.1:** `VICTORY_SEND_BAR` off por padrão (`host/send.rs`); `VICTORY_FIDELITYFX_DIR` preservado em `scripts/play.ps1`.
- **19.3 (parcial):** `Layout::configure_render_xor` conectado em `resource.rs`; correção dos 300+ depth twins (exclusão de `ALLOW_DEPTH_STENCIL` em `resource.rs host_waits`: `41–44` twins alive).
- **Etapas 20 e 21 (`victory-gpu`):** `VICTORY_ASK_FIRST`, `VICTORY_MAP_ONCE`, `VICTORY_GPU_ONLY_NO_WATCH`, `VICTORY_RANGE_MEMO`, `VICTORY_MIRROR_EVICT`, `VICTORY_VRAM_CAP_MB`, `VICTORY_METRICS_CSV`, `VICTORY_PANEL_CORNER=top-right`, `VICTORY_PORT_GUARD=1` (-95,1% contenção em `watch::guards`: `41,67 → 2,06 ms`).
- **Etapa 22B-1 (`d58badc8`):** blocos configuráveis de 32 MiB em `pool.rs`, telemetria 5s `shared breakdown (MB)` em `host.rs`/`shadow.rs`/`send.rs`, e flags de port guard + `VICTORY_ASK_FIRST=1` + `VICTORY_POOL_BEST_FIT=1` em `scripts/play.ps1`.

## Itens Ausentes / Revertidos (Confirmados)
- **`mimalloc` (18B.1):** NÃO está presente na árvore atual (alocador padrão do Windows/Rust). Reavaliar em `-Build release` após 21B.3 se necessário.
- **`VICTORY_VMEM_ALIGN4` / `align4` (19.2):** revertido junto com `crates/victory-shader` para `8ed9b0c3`.
- **Etapa 17 (`VIEWS_EPOCH` + dirty-skip em `State::bind`):** perdida em resets antigos; restauração agendada na **Etapa 21B.3**.

---

## Resultados Recentes — Etapas 21B.1 e 21B.2 (Flags)
Comparativo em `-Build release` (`znver3`) + `-Fsr4K quality` + `-Tuned` na Cena A (`0 LOST WRITES`, `0 being made`, `0.0 on the GPU`):

1. **21B.1 (`d58badc8` + `VICTORY_ASK_FIRST=1`):**
   - `submit_ms` caiu de `33,1 ms → ~28,7 ms` (mínimo `26,7 ms`; `front_copy_ms 5,2–5,6 ms`, `deferred_ms 3,9–4,9 ms`, `heaps_ms 3,0–3,7 ms`), mas `ask_once_ms` ainda marca `5,4–9,1 ms` (mediana `~7,5 ms`).
   - FPS estabilizado: **18,4–19,6 fps** (`50,9 ms/frame`).
   - `shared breakdown (MB)` isolou o vilão #1 dos `~7.800 MB` de D3D12 Shared: `loose_windows=4448–5988`, `card_staging=875`, `texture_staging_pool=192–544`, `shadow_buffers_shared=19`.
   - Memória CSV: `vram_used_mb ~12.000 MB` (PASS `≤ 12,5 GB`), `private_mb ~28.250 MB` (FAIL `< 22 GB`), `free_phys_mb ~3.170 MB` (FAIL `≥ 4 GB`), `pool_free_mb 2.385 MB`.

2. **21B.2 (Flags sem recompilar):**
   - **`VICTORY_POOL_BEST_FIT=1` — APROVADO (adicionado ao `-Tuned`):** `pool_free_mb` caiu de `2.598 MB → 1.227 MB` (**-1,37 GB** de fragmentação), `vram_used_mb 11.932 MB`, sem custo de CPU ou estabilidade.
   - **`VICTORY_ROOT_WINDOW_MB=4` — NEUTRO/ESTÁVEL:** reduziu `loose_windows` para `3.748 MB`, sem bugs visuais graves, mas `shared_used_mb` (`7.706 MB`) e `private_mb` (`28.196 MB`) ficaram estáveis (~2,8 GB de Shared fora dos 7 buckets, provável spill WDDM VRAM→RAM + `EXACT`/`RETIRED`).
   - **`VICTORY_WINDOW_KB=512` — DESCARTADO:** reduziu `private_mb` em ~1 GB, mas causou sobreposição em `LOOSE`, piorou `heaps_ms` (`+2 ms`), deixou FPS instável (`16–18 fps`) e gerou 1 crash.
   - **`VICTORY_INPLACE=1` — DESCARTADO POR ENQUANTO:** reduziu `working_mb` (`21,5 → 15,9 GB`) e `loose_windows` (`3.192 MB`), mas `shared_used_mb` subiu para `8.026 MB` e `private_mb` ficou em `27.859 MB` (recusa *page pool* do título).

---

## Próximo Passo Imediato (**Etapa 21B.3 — Corte de CPU**)
Com o jogo em **18–20 FPS** e `0.0 on the GPU` (card 58–67% busy):
1. Restaurar **Etapa 17** (`VIEWS_EPOCH` em `descriptor.rs` + dirty-skip em dois níveis em `State::bind` em `draw.rs`) e atacar `descriptor::copy_simple` / `create_placed_srv` para derrubar os `8–15 ms` de *"title had not submitted"*.
2. Eliminar flushes síncronos redundantes em `run_deferred` (`4,3–5,8 ms`, `host.rs:8032-8150`) e investigar por que `ask_once` ainda marca `6–8 ms` sob `VICTORY_ASK_FIRST=1`.
3. Meta antes da Etapa 22 (`feat/hw-rt-rdna4`): `submit_ms < 22 ms`, **27–30 FPS** estáveis (`≤ 33,3 ms`), e fechar o gate de memória (`free_phys ≥ 4 GB`, `VRAM ≤ 12,5 GB`).

# CONTEXTO-AGY — Estado Real do Repositório (`Game6` / `VIctory-Belobug`)

**Última atualização:** `2026-12-03` (Branch `feat/rt-revictory-rdna4`, HEAD `c1359aa6` — Etapas **21B.2a–21B.4** e **22.0–22.3** concluídas)
**Hardware de referência:** AMD Ryzen 7 5700X3D + AMD RX 9070 XT (RDNA 4, 16 GB VRAM, `wave64` nativo)
**Backend:** D3D12 + FidelityFX FSR 4.1.2 (`-Fsr4K quality -Tuned -Build release`, `RUSTFLAGS="-C target-cpu=znver3"`)

---

## Regra de Ouro Anti-Warmup
- **Evitar alterações não-calibradas em `crates/victory-shader` e na chave de `shader_cache.rs`** durante cortes de CPU/RAM em `victory-gpu`.
- Um bisect binário (`diagnostico_regressao_gpu_10x.md`) comprovou que alterações experimentais antigas em `victory-shader` (`without_early_outs`, `constant_trip_loop`, `sample_mask`, `align4/widen`) causaram regressão de 10× na GPU (`2,7 FPS`). A base de `crates/victory-shader` foi revertida para o HEAD limpo (`8ed9b0c3`) antes da Etapa 21B.
- Na **Etapa 22.2** (`473dc7f0`), foi feito o primeiro ajuste cirúrgico em `crates/victory-shader/src/emit/intersect.rs` (`bvh_boxes` box-a-box para reduzir pressão de VGPRs sob RT) com bump controlado de `TRANSLATOR_VERSION = 2` em `crates/victory-shader/src/lib.rs`.

---

## Histórico Consolidado na Árvore (`1ad94084..c1359aa6`)

### Base (Etapas 13C–21B.1)
- **Etapas 13C–18B:** `MAP_PENDING`/`flush_mapped`, `read_plain` com `safecopy`, `copied_unseen` em `shadow.rs`, `kept_raw`/`mirror_only` em `descriptor/host.rs`, cache de vertex/index buffers em `draw.rs`, `wide_each >= 64 KiB` (`host.rs`), `PLACED_TEXTURES` em `RwLock` (`resource.rs`), saves assíncronos em `xgamesave.rs` (`8ed9b0c3`).
- **Etapas 19–21B.0 / 21B.1 (`fe39f534`, `d58badc8`, `1ad94084`, `bd11c553`):**
  - `VICTORY_SEND_BAR` off por padrão, `Layout::configure_render_xor`, exclusão de `ALLOW_DEPTH_STENCIL` em `host_waits` (41–44 depth twins), `VICTORY_ASK_FIRST`, `VICTORY_MAP_ONCE`, `VICTORY_GPU_ONLY_NO_WATCH`, `VICTORY_RANGE_MEMO`, `VICTORY_MIRROR_EVICT`, `VICTORY_VRAM_CAP_MB`, `VICTORY_METRICS_CSV`, `VICTORY_PORT_GUARD=1`.
  - Blocos configuráveis de 32 MiB em `pool.rs`, telemetria 5s `shared breakdown (MB)`, `table_slot_cache` em `draw.rs`/`descriptor/host.rs`, e flags Z2 em `scripts/play.ps1` (`VICTORY_CARD_AWAKE=0`, `VICTORY_STORE_BESIDE=1`, `VICTORY_FILL_TITLE=1`, `VICTORY_PLACED_ORDER=1`, `VICTORY_WINDOWS_BAR_MB=3072`, `VICTORY_POOL_BEST_FIT=1`).

### Etapa 21B.2 — Correções P0 e Gate de RAM/VRAM (`b724938c..5e7aa935`)
- **21B.2a (`b724938c`):** 4 bugs P0 corrigidos: `shadow.rs` (`CARD_RESERVED`), `bcpack.rs` (rotação), `xmem.rs` (`arrange`/`free32`), `list.rs` (UAV) + guarda em `pipeline/make.rs`.
- **21B.2b (`dd9ca40c`):** `VICTORY_PRELUDE_POOL` fence-safe para allocators de prelude (`host.rs`, `host/preludes.rs`).
- **21B.2c (`c930272f`):** `VICTORY_WINDOW_REUSE`, `VICTORY_VIEW_FILLER` e `VICTORY_REAPER_LIMIT=4096` (`descriptor.rs`, `host.rs`, `shadow.rs`).
- **21B.2d (`de87ee4f`):** `VICTORY_VRAM_RESERVE` (`SetVideoMemoryReservation` com histerese), `VICTORY_CARD_POOL` (subalocação 64 KiB em `pool.rs`) e `VICTORY_TARGETS_SETTLE_MS=20000` (`resource.rs`, `residency.rs`, `host.rs`).
- **21B.2e (`5e7aa935`):** `VICTORY_COMMIT_VALVE` (`HeapCompact` cadenciado), `VICTORY_TRIM_IDLE` e `VICTORY_WINDOW_IDLE_S=60` (`residency.rs`, `pool.rs`, `shadow.rs`, `host.rs`).

### Etapa 21B.3 e 21B.4 — Cortes de CPU, Contenção de Locks e Indirect (`7dbc59c4..70899ff2`)
- **21B.3a (`7dbc59c4`):** `COMMIT_VALVE < 2 GiB`, `VICTORY_ASK_NEAR`, correção de `waited_flights` e `VICTORY_PRESENT_ALONE` (`host.rs`, `residency.rs`).
- **21B.3b (`f8551bd3`):** `VICTORY_INDEX_HEAP_SPANS` incremental em `draw.rs` e `VICTORY_PLACED_THROUGH` em `run_deferred` (`host.rs`).
- **21B.3c (`bf902899`):** `shadow.rs` fora de `BUFFERS.write()`, `Latch` em `wide()` e fast-path `has_pending` em `send_copied`.
- **21B.3d (`9e123bb1`):** `VICTORY_GPU_ONLY` (pool RT `0x20402000` em `xmem.rs`) e `VICTORY_WC_SUBRANGE_NO_BACK` em `memory.rs`/`watch.rs`.
- **21B.3e (`dd6388f8`):** `VICTORY_MIRROR_CACHE`, `VICTORY_RELEASE_BATCH` e `VICTORY_PRELUDE_FAST_PATH` (`descriptor.rs`, `descriptor/host.rs`, `draw.rs`, `host.rs`).
- **21B.3f (`d7833e0e`):** `VICTORY_FRONT_COPY_FAST` em `host.rs`/`shadow.rs` e `VICTORY_TEXTURE_HASH_BACKOFF` em `texture.rs`.
- **21B.4 (`70899ff2`, ponta de `a-publier`):** `VICTORY_INDIRECT_FAST` (cache de shadow e `host_signature` fixo em `draw.rs`).

### Etapa 22 — Infraestrutura RT, BVH e Contenção de VRAM (`2d63838b..c1359aa6`, branch `feat/rt-revictory-rdna4`)
- **22.0 (`2d63838b`):** `VICTORY_WARM_PROCESSES=8` (`apps/victory/src/warm.rs`), invariante `VICTORY_WC_NO_BACK` vs `VICTORY_BVH_BUILDER` (`shadow.rs`) e defaults seguros em `-RayTracing` (`scripts/play.ps1`).
- **22.1 (`868f6f3b`):** `VICTORY_BVH_ONE_ARENA` (arena virtual reservada com chunks sob demanda de 64 MiB), `VICTORY_BVH_COLD_SKIP` (backoff para páginas frias) e telemetria GPU `VICTORY_RT_STAMPS` (`memory.rs`, `host.rs`, `draw.rs`).
- **22.1b (`1084b244`):** restauração de `VICTORY_WC_NO_BACK=1` com piso `1024 KiB` (`VICTORY_WC_NO_BACK_MIN_KB=1024`) sob `VICTORY_BVH_BUILDER=1` (`shadow.rs`, `scripts/play.ps1`).
- **22.2 (`473dc7f0`):** otimização `bvh_boxes` box-a-box em `crates/victory-shader/src/emit/intersect.rs` (redução de VGPRs) e bump `TRANSLATOR_VERSION = 2` (`crates/victory-shader/src/lib.rs`).
- **22.3 (`c1359aa6`):**
  - `VICTORY_POOL_TRIM` (on por padrão, opt-out `0`) em `pool.rs`: libera blocos 100% vazios já descansados (`ready <= now`, fence-safe) quando o espaço livre agregado excede `256 MiB` (`64 MiB` sob pressão de VRAM ≥ 85%).
  - `memory::reserved_vram_bytes()` lock-free (`AtomicU64`) + headroom explícito de `1024 MiB` em `residency::vram_effective_budget` (`min(cap, budget - 1024 MiB)`) e gatilho de eviction acima de 88% do budget quando `VICTORY_BVH_BUILDER=1` ou `reserved_vram_bytes() > 0`.
  - Preset `-RayTracing` em `scripts/play.ps1` calibrado com `VICTORY_VRAM_CAP_MB = '11200'` (preservando overrides via `-More`).

---

## Baseline Consolidado — 21B.0 (Z1/Z2, Cena A, Raster)
`-Build release` (`znver3`) + `-Fsr4K quality -Tuned`:
- **FPS:** `21,3–23,6 fps` | spread `med 38,9–46,8 ms`, `p90 60,9–65,8 ms`, `worst 62,7–72,3 ms` (`0 drops`, `0 > 100 ms`).
- **GPU busy:** `81–83%` (`title idle 0,3–1,1 ms`, `card idle behind us 6,8 ms`) | `submit_ms` mediana `30,7 ms`.
- **Integridade:** `0 LOST WRITES`, `0 being made`.

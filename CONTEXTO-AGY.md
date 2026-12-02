# CONTEXTO-AGY — Estado Real do Repositório (`Game6` / `VIctory-Belobug`)

**Última atualização:** `2026-12-02` (Checkpoint Z2 — conclusão da **21B.0 (Z1/Z2)** e atualização de `-Tuned` em `scripts/play.ps1`)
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
- **Etapa 21B.0 / 21B.1 (Checkpoint Z2):** concluída com `VICTORY_CARD_AWAKE=0`, `VICTORY_STORE_BESIDE=1`, `VICTORY_FILL_TITLE=1`, `VICTORY_PLACED_ORDER=1` e `VICTORY_WINDOWS_BAR_MB=3072` no bloco `-Tuned` de `scripts/play.ps1` (`WINDOWS_BAR_LINE` dispensado — teto 80% já liberou 2,25 GB).

## Itens Ausentes / Revertidos (Confirmados)
- **`mimalloc` (18B.1):** NÃO está presente na árvore atual (alocador padrão do Windows/Rust). Reavaliar em `-Build release` após 21B.3 se necessário.
- **`VICTORY_VMEM_ALIGN4` / `align4` (19.2):** revertido junto com `crates/victory-shader` para `8ed9b0c3`.
- **Etapa 17 (`VIEWS_EPOCH` + dirty-skip em `State::bind`):** perdida em resets antigos; restauração agendada na **Etapa 21B.3**.

---

## Baseline Consolidado — 21B.0 (Z1/Z2, Cena A)
`-Build release` (`znver3`) + `-Fsr4K quality -Tuned`:
- **FPS:** `21,3–23,6 fps` | spread `med 38,9–46,8 ms`, `p90 60,9–65,8 ms`, `worst 62,7–72,3 ms` (`0 drops`, `0 > 100 ms`).
- **GPU busy:** `81–83%` (`title idle 0,3–1,1 ms`, `card idle behind us 6,8 ms`) | `submit_ms` mediana `30,7 ms`.
- **Memória:** `free_phys 5.602 MB` (PASS `≥ 4 GB`), `shared_used_mb 6.191 MB` (`loose_windows 1.476 MB`), `private_mb 27.446 MB`, `vram_used_mb 13.090 MB` (budget `14,7 GB`, FAIL vs `≤ 12,5 GB`), `pool_free 1.381 MB`.
- **Integridade:** `0 LOST WRITES`, `0 being made`.
- **Alerta de auditoria:** Z1 sozinho elevou `vram_used_mb` em `+1.245 MB` (budget `13,2 → 14,7 GB`); revalidar se VRAM não cair para `≤ 12,5 GB` após a 21B.2.

---

## Próximo Passo Imediato (**Etapa 21B.2**)
Manter `crates/victory-shader` congelado.
1. **4 bugs P0:** `shadow.rs:6058`, `bcpack.rs`, `xmem::arrange`, `list.rs:791` + `pipeline/make.rs:467`.
2. **Gate de RAM/VRAM:** `VICTORY_PRELUDE_POOL`, `WINDOW_REUSE`, `VIEW_FILLER`/`REAPER_LIMIT`, `COMMIT_VALVE`/`TRIM_IDLE`, `VRAM_RESERVE`, `CARD_POOL`, `TARGETS_SETTLE_MS`.
3. Revalidar VRAM `≤ 12,5 GB` (alerta Z1) e seguir para corte de CPU (`VIEWS_EPOCH` + dirty-skip em `State::bind`) antes da Etapa 22 (`feat/hw-rt-rdna4`).

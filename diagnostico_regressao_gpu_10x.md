# Diagnóstico da Regressão de 10× na GPU

Diagnóstico concluído (somente leitura; nenhum arquivo alterado, nada compilado ou executado).

---

### 1. Fronteira temporal e estado do repositório

* **Binários em disco**:
  * `F:\VIctory-Belobug\target\diag\victory.exe`: `17.262.080` bytes, `30/11/2026 20:35:44`. Contém a string `us/1k` (e `non_view_neg hit ... miss ...`), `copystat` (`on the GPU`), **`indirect mesh dispatches dropped` = `True`**, e **NÃO** contém `front copy profile per frame`, `bind profile per frame`, `VICTORY_VMEM_ALIGN4`, `sample_mask=1`, `a lane write where not every lane runs`, `VICTORY_ASK_FIRST`, `VICTORY_RANGE_MEMO`, `VICTORY_MIRROR_EVICT`, `VICTORY_VRAM_CAP_MB` ou `VICTORY_GPU_ONLY_NO_WATCH`. Corresponde ao perfil do binário anterior (`21-6-fix`, 20,6 FPS).
  * `F:\VIctory-Belobug\target\release\victory.exe`: `12.196.352` bytes, `01/12/2026 20:26:46`. Compilado do working tree atual (33 arquivos modificados): **NÃO** tem `us/1k`, **TEM** `front copy profile per frame`, `bind profile per frame`, `sample_mask=1`, `VICTORY_VMEM_ALIGN4`, `indirect mesh dispatch dropped` (ativo), `reasons: ` em `card_steps`, etc.
* **Relação `game6/main` (`988b0aee`) → `HEAD` (`8ed9b0c3`) → Working tree**:
  * `988b0aee..8ed9b0c3` altera **apenas 1 arquivo**: `crates/victory-hle/src/modules/xgamesave.rs` (+194/−5).
  * Em [draw.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/draw.rs#L4335-L4365), tanto `988b0aee`, quanto `8ed9b0c3`, quanto o working tree atual **não têm `us/1k`** em `indirect_profile_line` (essa string só existiu em uma edição não commitada que gerou `target\diag\victory.exe` em 30/11). O diff atual em `draw.rs` manteve a linha `indirect profile per frame` igual à de `HEAD` e acrescentou `BIND_PROF` (`bind profile per frame`), `sample_mask`, `dispatch_mesh_indirect`, `non_view_slots` e `ready_table_entries`.
  * **Conclusão da fronteira**: 100% da regressão de 10× na GPU e dos 300 depth twins está contida exclusivamente nos **33 arquivos modificados do working tree atual** (todos introduzidos após `30/11 20:35`).

---

### 2. Auditoria de `git diff crates/victory-shader/` (emissão ativa por padrão)

Nota: [lib.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/lib.rs#L29) subiu `TRANSLATOR_VERSION` de `1` para `2`, invalidando o cache de shaders e aplicando todas as mudanças abaixo a todos os shaders do jogo.

| Mudança (ativa por padrão) | Localização | Risco de 5–10× GPU / quebrar Early-Z | Toggle por env var (A/B sem recompilar)? |
|---|---|---|---|
| **Remoção incondicional de early-outs em TODOS os Pixel Shaders (`without_early_outs` + `exp null`)** | [mod.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/mod.rs#L550-L558), [ir.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/ir.rs#L756-L765) | **ALTÍSSIMO (5–10× provável)**. Apaga `s_cbranch_execz -> exp null; s_endpgm` em todo PS. Waves inteiras descartadas (céu, fundo, alpha-test, dither, early-out de iluminação/tiles/partículas) deixam de sair cedo (`discard; ret` no ramo) e percorrem o corpo inteiro do PS — executando ALU, loops escalares e `image_sample` sem branch (`lower.rs:11858-11904` só faz `select` na escrita) — adiando `dx.op.discard` para o `export` final ([lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L12960-L12970)). | **NÃO** (exige patch/gate). |
| **Remoção de `LOOP_LIMIT` em `constant_trip_loop`** | [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L2845), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L13383-L13388), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L13419-L14012) | **ALTO (pode multiplicar custo em 5–10×)**. Antes, todo loop em PS era cortado em `128` iterações (`1<<7`), MS/VS em `256` (`1<<8`) e CS em `4096` (`1<<12`). `terminates_in_constant_steps` **não impõe teto de iterações**: qualquer loop com bound constante alto (e.g. 512–65535) passa a rodar integralmente sem `LOOP_LIMIT` (além de combinar-se com `without_early_outs` em loops de PS com contador escalar). | **NÃO** (contorna até `VICTORY_LOOP_LIMIT`; exige patch/gate). |
| **2×2 quad sample mask (`OMSetSampleMaskX` → `translate_masked` / `emit_sample_mask`)** | [mod.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/mod.rs#L482-L484), [mod.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/mod.rs#L884), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L1849), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L3358-L3417) | **ALTO — QUEBRA EARLY-Z/HI-Z**. Ativado sempre que o jogo chama `0x470` (`OMSetSampleMaskX`) com `mask != u64::MAX` (inclusive se passar máscara de cobertura cheia de 1x MSAA como `0x0001_0001_0001_0001` ou `0xFFFFFFFF`!). Injeta `dx.op.discard` no bloco de entrada do PS e desliga `EARLY_DEPTH_STENCIL`: no RDNA, a simples presença de `discard` **desabilita o Early-Z/Hi-Z automático de hardware**, forçando o PS a rodar em todos os pixels ocluídos (além de compilar PSOs mascarados de forma síncrona na thread de gravação). | **NÃO** (exige patch/gate). |
| **Alinhamento dword `vmem_align4` (`addr & !3`) em loads escalares/buffer/untyped** | [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L1537-L1544), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L4058-L4060), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L6894-L6896), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L7520-L7522), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L12583-L12591) | **BAIXO** (~1 ALU `and` por load; não gera 10× sozinho, mas entra na chave do cache de shaders). | **SIM**: `VICTORY_VMEM_ALIGN4=0` (chaveado em [shader_cache.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/shader_cache.rs#L126)). |
| **Wave-wide (`widen`) em CS para `v_readlane_b32` / `v_writelane_b32` com `!all_wave_lanes`** | [mod.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/mod.rs#L719-L720), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L2081-L2087), [lower.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L9597-L9625) | **MÉDIO** (em RDNA 4 `host_max_wave() == 64`, o bloco `mod.rs:716` ainda dispara `widen`, alargando branches per-lane para wave-wide em compute shaders que usam `v_readlane`/`v_writelane`). | **PARCIAL**: `VICTORY_WAVE_WIDE=0` desliga `widen` (porém a recusa em `lower.rs:9597/9620` continua ativa, o que derruba esses CS em vez de revertê-los). |
| **Validação `FSPX_METADATA_VERSION == 0x403`** | [native.rs](file:///F:/VIctory-Belobug/crates/victory-shader/src/native.rs#L506-L508) | **NULO** (apenas rejeita FSPX desconhecido; não desacelera GPU). | **NÃO**. |

---

### 3. Auditoria de `victory-gpu` (`list.rs`, `pipeline.rs`, `host.rs`, `resource.rs` e correlatos)

#### (a) Causa exata dos **300 depth twins (`format: 53`)** no menu
* **Causa raiz provada**: [resource.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/resource.rs#L1688-L1701) (`host_waits`):
  ```rust
  if r.desc.flags & UNORDERED != 0
      && footprint(&r.desc).is_some_and(|f| f.size <= SMALL_UAV_BYTES)
  {
      return false;
  }
  ```
* `host_waits` passou a retornar `false` para **qualquer** textura com `UNORDERED` (`flags & 4`) e tamanho `<= 4 MiB`, **sem excluir texturas depth-stencil (`flags & 2`)**.
* Como resultado, no momento em que o título cria descritores UAV para texturas pequenas de depth+UAV (`flags & 6 == 6`, família 16-bit `format: 53` / `118..=120`) no menu/boot, `descriptor.rs:1361` (`waiting_texture`) deixa de mantê-las lazy → [descriptor/host.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/descriptor/host.rs#L4759-L4766) chama imediatamente `twin_resource` / `twin_plane_resource` → `hosted(this, true)` → [twin_texture](file:///F:/VIctory-Belobug/crates/victory-gpu/src/resource.rs#L462-L603), criando ~300 texturas depth + ~300 depth twins `format: 53` (`R16_TYPELESS`) já no menu (antes ficavam adiadas até o primeiro uso real: `0 -> 41`).
* **Impacto secundário**: além da alocação ansiosa de 300 recursos+twins, slots UAV dessas texturas deixam de ficar nulos na heap (podendo disparar `twin_use`/`twin_copy`/`pass_plane` se acessados por índice).
* **Toggle**: `host_waits` não tem env var própria; `VICTORY_DEPTH_TWINS=0` desativa todos os depth twins como teste A/B extremo ([resource.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/resource.rs#L477)).

#### (b) Trabalho extra / stalls / barreiras na GPU em `list.rs`, `pipeline.rs`, `host.rs`, `resource.rs`
1. **`DispatchMeshX` indireto deixou de ser descartado (`list.rs` + `draw.rs`)** — **SUSPEITO FORTE DE CARGA GPU**:
   * Em `target\diag\victory.exe` (`21-6-fix`), [list.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list.rs#L1947-L1979) **descartava** todo `DispatchMeshX` com `indirect != 0` (`indirect mesh dispatches dropped`).
   * No working tree atual, [list.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list.rs#L1955-L1958) chama [draw.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/draw.rs#L3659-L3663) (`dispatch_mesh_indirect` → `execute_indirect(MESH=10, STRIDE=12, max=1)`). Isso injeta na GPU **todos os draws de mesh shader indireto via `DispatchMeshX`** (mais os dispatches compute de clamp + barreiras do scratch buffer quando fora de batch/window).
   * **Toggle**: `VICTORY_MESH_TEST=skip` ([draw.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/draw.rs#L4530)) pula todos os mesh indirects (serve de teste A/B rápido para saber se a carga de 350 ms vem de mesh draws).
2. **`OMSetSampleMaskX` ativado no slot 142 (`0x470`)** — **SUSPEITO FORTE (Early-Z + compilação síncrona de PSO)**:
   * [list.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list.rs#L2498), [list/thin.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list/thin.rs#L909), [draw.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/draw.rs#L1137-L1148), [pipeline/make.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/pipeline/make.rs#L428-L442).
   * Antes era `ignored_state` (o próprio comentário antigo dizia: *"0x470 `(u64)`, called from the title's state flush"*). Agora, qualquer chamada com `mask != u64::MAX` troca para `ready_masked` (que compila `HostPipeline::new_masked` sincronamente no thread de gravação, sem worker) e roda o PS com `discard` + Early-Z desabilitado.
3. **Outras mudanças em `list.rs` / `host.rs` / `resource.rs` (descartadas como causa dos 350 ms de GPU)**:
   * `BeginQuery`/`EndQuery`/`ResolveQueryData` ([list.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list.rs#L1554-L1649), [query.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/query.rs#L248-L253)): **desligado por padrão** (`VICTORY_OCCLUSION_QUERIES=1` necessário).
   * Aliasing barrier em [host.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host.rs#L7371): agora só emite se `copy.pooled && *first_upload` (menos barreiras que antes).
   * `VICTORY_ASK_FIRST` ([host.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host.rs#L6059-L6065), [host.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host.rs#L6182-L6192)): quando há stall (`waited_flights == true`), refaz `ask_once` sincronamente — adiciona CPU, não 350 ms de GPU 99% busy.
   * `VICTORY_VRAM_CAP_MB` (`13824` MiB em [residency.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/residency.rs#L346)): com VRAM em 11,1 GB, `vram_capped` é `false` (não disparou).
   * `VICTORY_MIRROR_EVICT` ([shadow.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/shadow.rs#L3307-L3364)), `VICTORY_RANGE_MEMO` ([shadow.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/shadow.rs#L4384-L4409)), `VICTORY_GPU_ONLY_NO_WATCH` ([resource.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/resource.rs#L1056), [xmem.rs](file:///F:/VIctory-Belobug/crates/victory-hle/src/modules/xmem.rs#L160-L164)): afetam RAM/CPU, não saturam GPU em 99% / 350 ms.

#### (c) Conflito `BEHIND_PLACED` (`0,75–1,00`/frame) em `card_steps`
* Em [card_steps.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host/card_steps.rs#L348-L421), **a lógica de `plan()` e `BEHIND_PLACED` não foi modificada** no working tree — apenas foi adicionado o log das razões (`REFUSED_REASONS`).
* **Por que era `0` em `21-6-fix` e virou `0,75–1,00` agora**: `card_steps` só roda `plan()` quando existe um flight anterior **ainda em execução na GPU** (`!line.written.is_empty()` em [card_steps.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host/card_steps.rs#L669-L675)). Em `21-6-fix`, a GPU era rápida o bastante para os flights terminarem antes da submissão seguinte. Agora, com a GPU travada por **220–460 ms (99% busy)**, todo frame encontra flights pendentes → dispara `card_steps::plan` → bate em `BEHIND_PLACED` (amplificado porque [play.ps1](file:///F:/VIctory-Belobug/scripts/play.ps1#L22-L60) liga `VICTORY_CARD_STEPS=2` mas **não** liga `VICTORY_PLACED_ORDER=1`, fazendo [card_steps.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host/card_steps.rs#L322-L324) recusar qualquer sobreposição mesmo fora de ordem) → cai em `relay_wait`/`settle` síncrono ([host.rs](file:///F:/VIctory-Belobug/crates/victory-gpu/src/host.rs#L6083-L6095)), expondo os 220–460 ms da GPU na métrica `on the GPU`.
* **Conclusão sobre `BEHIND_PLACED`**: é **efeito colateral** da fila de GPU saturada em 10× (agravado por `VICTORY_PLACED_ORDER` desligado), não a causa dos 99% GPU busy.

---

### 4. Veredito — Top 3 suspeitos rankeados (causa raiz da regressão de 10× na GPU)

1. **`ir::without_early_outs` incondicional em TODOS os Pixel Shaders** (em sinergia com **`constant_trip_loop` sem teto de iterações**)
   * **Onde**: [crates/victory-shader/src/emit/mod.rs:550-558](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/mod.rs#L550-L558) + [crates/victory-shader/src/ir.rs:756-765](file:///F:/VIctory-Belobug/crates/victory-shader/src/ir.rs#L756-L765) (e secundariamente [crates/victory-shader/src/emit/lower.rs:2845](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L2845) / [13419-14012](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L13419-L14012)).
   * **Por quê #1**: É a mudança mais agressiva diretamente no custo por pixel de **toda a cena** (explica perfeitamente `~36 ms → ~350 ms` com `99% GPU busy` mesmo com 2,5 GB de VRAM livre). Elimina todo early-out de wave (`s_cbranch_execz -> exp null`) em pixel shaders — forçando waves descartadas/vazias a executar 100% dos texture samples, ALU e loops escalares do shader inteiro antes do `discard` no export final — e, ao mesmo tempo, `constant_trip_loop` remove o teto anterior de `128` iterações em PS (`256` MS/VS, `4096` CS) sem limite superior.
   * **Como isolar/corrigir**: **NÃO possui env var** — exige **1 patch cirúrgico de gate/reversão** (colocar `VICTORY_PS_KEEP_HELPERS=1` opt-in em `emit/mod.rs:550` e `VICTORY_CONST_TRIP=1` opt-in ou teto em `lower.rs:2845`, ambos incluídos na chave de `shader_cache.rs`).

2. **`OMSetSampleMaskX` (`0x470`) injetando `discard` e matando Early-Z/Hi-Z no hardware**
   * **Onde**: [crates/victory-gpu/src/list.rs:2498](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list.rs#L2498), [crates/victory-gpu/src/draw.rs:1137-1148](file:///F:/VIctory-Belobug/crates/victory-gpu/src/draw.rs#L1137-L1148), [crates/victory-shader/src/emit/lower.rs:3358-3417](file:///F:/VIctory-Belobug/crates/victory-shader/src/emit/lower.rs#L3358-L3417).
   * **Por quê #2**: O jogo chama `0x470` no seu *state flush* padrão. Se passar qualquer máscara de 1x/4x MSAA diferente de `u64::MAX` (ex.: `0x0001_0001_0001_0001` ou `0x0000_0000_FFFF_FFFF`), `self.sample_mask.is_some()` ativa `translate_masked` em massa → injeta `dx.op.discard` no início do PS → **desativa Early-Z/Hi-Z de hardware no RDNA** (multiplicando overdraw de pixel shader em 5–10×) além de compilar PSOs sincronamente em [pipeline/make.rs:428](file:///F:/VIctory-Belobug/crates/victory-gpu/src/pipeline/make.rs#L428).
   * **Como isolar/corrigir**: **NÃO possui env var** — exige **1 patch cirúrgico de gate** em `State::set_sample_mask` (`draw.rs:1137`, ex.: `VICTORY_SAMPLE_MASK=1` opt-in).

3. **Ativação de `DispatchMeshX` indireto (`indirect != 0`) + criação ansiosa de 300 depth twins em `host_waits`**
   * **Onde**:
     * `DispatchMeshX` indireto: [crates/victory-gpu/src/list.rs:1953-1979](file:///F:/VIctory-Belobug/crates/victory-gpu/src/list.rs#L1953-L1979) + [crates/victory-gpu/src/draw.rs:3659-3663](file:///F:/VIctory-Belobug/crates/victory-gpu/src/draw.rs#L3659-L3663).
     * 300 depth twins `format: 53`: [crates/victory-gpu/src/resource.rs:1688-1701](file:///F:/VIctory-Belobug/crates/victory-gpu/src/resource.rs#L1688-L1701).
   * **Por quê #3**: Em `21-6-fix`, todo `DispatchMeshX` indireto era descartado; agora executa na GPU (somando geometria/partículas/clamps que antes custavam 0 ms). Já `host_waits` é **100% comprovadamente** a causa direta dos `300 -> 312` depth twins `format: 53` no menu (faltou `&& r.desc.flags & 2 == 0` para excluir depth-stencil) e pode disparar trabalho extra de `twin_copy`/`pass_plane`.
   * **Como isolar/corrigir**:
     * **Testes A/B imediatos sem recompilar**: `VICTORY_MESH_TEST=skip` (testa se a carga GPU vem dos mesh indirects), `VICTORY_DEPTH_TWINS=0` (testa impacto dos 300 depth twins), `VICTORY_VMEM_ALIGN4=0` (descarta `align4`) e `VICTORY_PLACED_ORDER=1` (reduz recusas `BEHIND_PLACED`).
     * **Patch cirúrgico em `resource.rs:1697`**: adicionar `&& r.desc.flags & 2 == 0` (excluir `ALLOW_DEPTH_STENCIL`) em `host_waits` elimina imediatamente os 300 depth twins espúrios no menu.

# Duck

Terminal nativo para Windows (Rust + GPU) com **mux persistente** (o "tmux"
embutido), **orquestração de agentes de IA** e config em **Lua**. Junta o
WezTerm (janela GPU, config Lua, mux) com o herdr (estado dos agentes, API para
um agente controlar os outros), mais o que a [pesquisa](PESQUISA.md) trouxe de
Warp, Ghostty, kitty, Zellij, Wave e Kiro.

- Fechar a janela não mata nada, e **nem um crash do server mata**: cada
  shell vive num processo próprio (`ptyhost`) e o server novo reconecta.
- O terminal sabe quais panes têm um agente (Claude, Codex, Kiro…) e em que
  estado estão: `working`, `blocked`, `done` ou `idle`. Você pode aprovar ou negar o pedido do agente sem
  trocar de aba.
- Cada comando vira um **bloco** com exit code e duração. Dá para pular entre
  prompts e copiar só a saída do último comando.
- Agentes controlam o terminal pela CLI ou por **MCP**.

Roadmap e status: [FUNCIONALIDADES.md](FUNCIONALIDADES.md).
Instalar e configurar passo a passo (extensões, rotinas, problemas comuns):
[PLAYBOOK.pt-BR.md](PLAYBOOK.pt-BR.md).

## Instalar

```powershell
pwsh -File D:\Tools\Duck\install.ps1                 # compila, PATH, ~/.duck.lua, atalho
pwsh -File D:\Tools\Duck\install.ps1 -Boot           # + abre no logon restaurando o checkpoint
pwsh -File D:\Tools\Duck\install.ps1 -ClaudeHooks    # + estado dos agentes por hook do Claude Code
duck doctor                                          # confere config, server, hooks, WSL
```

São dois executáveis com o mesmo código, como `wezterm.exe` / `wezterm-gui.exe`:

- **`duck.exe` (console):** CLI e subcomandos. Sem argumentos, abre a
  janela e devolve o terminal na hora.
- **`duckw.exe` (sem console):** a janela, usada pelos atalhos e pelo boot,
  e os processos de fundo.

Para compilar, precisa do Rust (`winget install Rustlang.Rustup`) e do MSVC Build Tools.

## Atalhos (padrão, todos configuráveis)

| Atalho | Ação |
|---|---|
| `Ctrl+Shift+P` | Paleta de comandos (busca fuzzy, mostra o atalho de cada ação) |
| `Ctrl+Shift+1` | Menu Orquestração: agentes, loop, mapa, caixa de entrada, worktree |
| `Ctrl+Shift+2` | Menu Extensões: painéis e comandos das extensões |
| `Ctrl+Shift+3` | Menu Janela: abas, panes e workspaces |
| `Ctrl+Shift+4` | Menu Configuração |
| `Ctrl+Shift+/` | Todos os atalhos ligados, com o nome de cada comando |
| `Ctrl+,` | Configurações: cada opção com o valor atual; Enter muda, ←/→ ajustam |
| `Alt+\` / `Alt+-` | Dividir à direita / abaixo |
| `Alt+W` / `Alt+Z` | Fechar pane / zoom do pane |
| `Ctrl+Shift+W` | Fechar a aba (todos os panes dela) |
| `Alt+F` | Pane flutuante (abre/esconde; continua rodando escondido) |
| `Alt+←↑→↓` | Focar pane vizinho |
| `Alt+P` | Modo redimensionar (`h/j/k/l` ou setas, `Esc` sai) |
| `Alt+R` | Renomear aba (nome fixo: o título que o agente põe no terminal não muda mais a aba; vazio volta ao automático) |
| `Alt+A` | Painel de agentes (`Enter` foca, `Ctrl+Y` aprova, `Ctrl+N` nega) |
| `Ctrl+Shift+H` | Sessões do Claude para retomar (todos os perfis) |
| `Ctrl+Shift+I` / `Ctrl+Shift+Y` | Painel do agente / linha do tempo (diff, voltar e desfazer cada passo) |
| `Ctrl+Shift+Enter` | Editor de comando (várias linhas, Ctrl+Z) |
| `Ctrl+Shift+Z` | Modo foco |
| `Ctrl+Shift+Home` | Tela inicial (projetos, sessões, ações) |
| `Ctrl+Alt+B` | Abas na lateral / recolher a lateral |
| `Alt+↑↓` / `Alt+Enter` | Autocompletar: escolher / aceitar |
| `Ctrl+Shift+A` | Agent Manager: todos os agentes em grade, ao vivo |
| `Ctrl+Shift+U` | Mapa dos agentes: agentes, panes filhos e subagentes em árvore |
| `Ctrl+Shift+J` | Caixa de entrada: o que espera você e os avisos que passaram |
| `Ctrl+Shift+N` | Novo agente (perfis; opção "em worktree nova") |
| `Ctrl+Shift+E` | Corrigir com agente o último comando que falhou (ou clique na faixa vermelha) |
| `Ctrl+Shift+M` | Recado para o agente, entregue quando ele parar |
| `Ctrl+Shift+K` | Bifurcar a sessão do agente num pane novo |
| `Ctrl+Shift+D` | Revisar o diff linha a linha e mandar os comentários ao agente |
| `Ctrl+Shift+R` | Histórico de comandos de todos os panes (desta pasta primeiro) |
| `→` no fim da linha | Aceita a sugestão inline (texto fantasma do histórico) |
| `Ctrl+Shift+↑` / `↓` | Prompt anterior / próximo (blocos de comando) |
| `Ctrl+Shift+O` | Copiar a saída do último comando |
| `Ctrl+Shift+Espaço` | Hints: rótulos em URL/caminho/hash/IP (minúscula copia, maiúscula abre) |
| `Ctrl+Shift+B` | Broadcast: digitar em todos os panes da aba |
| `Ctrl+Shift+L` | Pane privado (fora do autosave e da leitura por agentes) |
| `Ctrl+Shift+T`, `Ctrl+Tab` | Nova aba, próxima aba |
| `Alt+Q` | Volta para a aba anterior (alterna entre as duas últimas, de qualquer workspace) |
| `Ctrl+Alt+T` | Reabre a última aba fechada: pasta, splits e, se tinha agente, retoma a sessão |
| `Ctrl+Alt+P` | Fixa/solta a aba (fica à esquerda, só o ícone, e pede confirmação para fechar) |
| `Ctrl+Alt+A` | Vai para o agente que pede aprovação (de novo: o próximo; fecha o aviso do canto) |
| `Ctrl+Alt+F` | PiP: o pane aparece pequeno no canto das outras abas (clique volta para ele) |
| `Alt+Shift+←↑→↓` | Troca o pane de lugar com o vizinho (ou arraste o cabeçalho sobre outro pane) |
| `Ctrl+Alt+K` | Densidade compacta / confortável |
| Clique direito na aba | Menu da aba: fixar, renomear, cor, mover, fechar, reabrir a última fechada |
| `Ctrl+Shift+S` | Trocar de workspace (inclui as pastas do zoxide) |
| `Ctrl+Alt+N` | Criar/ir para workspace |
| `Ctrl+Alt+S` / `R` / `D` | Salvar / restaurar / apagar estado de workspace |
| `Ctrl+Shift+F` | Buscar no scrollback (`/regex/` também) |
| `Ctrl+Shift+G` | Filtrar o scrollback: lista só as linhas que casam |
| `Ctrl+Shift+X` | Modo cópia (vim: `hjkl`, `v` marca, `y` copia) |
| `Ctrl+Shift+C` / `V` | Copiar / colar (seleção com mouse já copia) |
| `Ctrl+clique` | Abrir link; em `arquivo:linha:coluna` abre no VS Code (`editor` na config) |
| `Ctrl+clique` no `+` (ou em "Nova aba") | Aba de administrador: no Windows abre uma janela do Duck como Administrador (UAC), com sessões próprias, como no Windows Terminal; no Linux/macOS abre uma aba com `sudo -s` |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | Fonte maior / menor / padrão |

**Quick terminal:** `duck --quick` (ou `install.ps1 -Boot` com
`duck install --quick`) deixa um terminal escondido no topo da tela.
`Ctrl+'` desce e sobe esse terminal, que some ao perder o foco.

## Visual (rodada de UI/UX)

- **Barra de titulo propria:** inicio, chip do workspace, abas em pilula, o
  sino da caixa de entrada (fixo ao lado do minimizar, do mesmo tamanho, com
  o numero de nao lidos) e os botoes da janela. Arraste a area vazia para mover; duplo clique maximiza; as
  bordas redimensionam.
- **Rodape:** o status da config (funcao `status`) e um badge por extensao (sistema, agentes, Azure, Jira...).
  Clique abre o painel; arrastar reordena. `ui = { footer = false }` esconde.
  A Agenda mostra a próxima reunião com contagem regressiva; faltando 10 min
  (`join_minutes`) e com link, o clique no badge entra direto na reunião.
- **Revisões pendentes:** paleta → "Extensões: revisões pendentes" junta os
  PRs que esperam sua revisão no GitHub e no Azure numa lista só, o que espera
  há mais tempo primeiro; Enter abre o PR.
- **Barra de atalhos:** abaixo do rodape, os atalhos principais com as teclas
  (clique tambem funciona). Troque a lista em `shortcuts` e esconda com
  `ui = { shortcuts = false }`. Os menus por assunto (`Ctrl+Shift+1..4`) sao a
  paleta filtrada; mude ou crie menus em `menus`:
  ```lua
  shortcuts = {
    { label = 'Paleta', action = A('palette') },
    { label = 'Orquestração', action = A('menu', 'orquestracao') },
    { label = 'Deploy', action = A('menu', 'deploy') },
  },
  menus = {
    -- prefixos do rotulo (ou da dica) dos comandos da paleta, sem acento/caixa
    deploy = { title = 'Deploy', match = { 'Azure', 'Git:' } },
  },
  ```
- **Avisos:** sempre pelo cartao do Duck no canto da tela (fora da janela),
  com os botoes (Aprovar/Negar/Abrir, acoes da extensao). Agente avisa quando
  voce nao esta olhando para ele (janela sem foco ou outro pane ativo);
  extensoes e loops avisam sempre. Em tela cheia vira o toast nativo do
  Windows. Tudo fica tambem na caixa de entrada.
- **Abas:** icone do processo (pwsh, WSL, SSH) ou avatar do perfil do agente;
  ponto pulsando enquanto o agente trabalha, ambar quando pede aprovacao,
  ✓ quando termina; barra de progresso (plano do agente ou OSC 9;4); ✕ no
  hover e clique do meio fecham; arrastar reordena; soltar fora da janela
  abre a aba numa janela nova; parar o mouse em cima mostra a previa.
- **Abas verticais:** `tab_bar = 'left'` (ou `Ctrl+Alt+B`), agrupadas por
  workspace; o mesmo atalho recolhe para so icones.
- **Panes como cartoes:** cantos arredondados, sombra, respiro e brilho no
  ativo; o divisor engrossa no hover e arrasta com o mouse; abrir, fechar e
  zoom animam; cabecalho com pasta, branch, comando rodando e tempo.
- **Blocos de comando:** cada comando vira um cartao (verde/vermelho), com selo
  de exit e duracao. No hover: copiar a saida, re-executar, recolher, mandar
  ao agente e fixar no topo do pane. Saida com mais de 300 linhas nasce
  recolhida.
- **Abas fixadas:** `Ctrl+Alt+P` ou clique direito → "Fixar". Ficam à
  esquerda, só com o ícone (avatar do agente ou do shell) e o estado, sem o ✕;
  fechar pede confirmação. A ordem fixadas/soltas se mantém ao arrastar.
- **Rolagem pausada:** rolou para cima e o comando continua escrevendo? A tela
  fica parada e aparece o botão "↓ 120 linhas novas"; o clique volta ao fim.
- **Paleta:** com a busca vazia, os 6 comandos usados por último vêm primeiro;
  na busca, os mais usados desempatam (fica em `palette.json`).
- **Minimapa:** a barra de rolagem mostra cada comando (verde ok, vermelho
  falhou) e as ocorrencias da busca; clique pula para o ponto.
- **Agentes:** painel lateral (`Ctrl+Shift+I`) com plano, tokens e custo;
  linha do tempo da sessao (`Ctrl+Shift+Y`); aviso no canto da tela com
  Aprovar/Negar/Abrir quando um agente fora de vista pede algo (protocolo
  `duck://`).
- **Digitacao:** editor de comando (`Ctrl+Shift+Enter`: varias linhas,
  selecao, Ctrl+Z/Y); popup de autocompletar (`Alt+↑↓` escolhe, `Alt+Enter`
  aceita); realce do comando; cursor que desliza.
- **Temas:** galeria com previa ao vivo; tema gerado do papel de parede;
  sliders de espacamento, tamanho, peso, opacidade e raio; ligaduras e
  variantes da fonte; shaders prontos (CRT, brilho, grao); icones Nerd Font
  embutidos.
- **Navegacao:** paleta unica (comandos, abas de todos os workspaces, sessoes,
  historico e arquivos do repo) com atalhos em teclas e dica de atalho depois
  do 3o uso; tela inicial (`Ctrl+Shift+Home`); modo foco (`Ctrl+Shift+Z`);
  troca de workspace com transicao; busca com contador (`3/27`) e marcas no
  minimapa.
- **Atualizar sem perder sessoes:** `duck cli restart-server` (ou a paleta)
  grava o layout e reinicia o server; os shells continuam. Nao use
  `kill-server` para isso: ele fecha todos os shells.
- **Automacao:** `duck cli gui-action --name home` dispara qualquer acao da
  janela (`--args '["right"]'` para argumentos).

## Fluxos de agente

- **Corrigir com agente:** comando que falhou → faixa vermelha → clique (ou
  `Ctrl+Shift+E`). O comando, o exit e a saída vão para o agente da aba; se
  não houver um, abre um ao lado. Entra na fila: um agente ocupado recebe
  quando parar.
- **Agente em worktree:** `Ctrl+Shift+N` → "em worktree nova". O Duck cria
  `<repo>-<branch>` com a branch nova e abre o agente lá numa aba `⎇ branch`.
  Ao terminar, use a paleta → "Git: finalizar worktree" para ver o diff,
  mesclar na branch base ou remover a worktree. Cada worktree ganha uma porta
  própria em `DUCK_PORT` (4100, 4110...), para dois servidores de
  desenvolvimento não brigarem. Um `.duck-worktree.json` na raiz do repo
  prepara a cópia:
  `{"copy": [".env"], "env": {"PORT": "{port}"}, "setup": "npm ci", "teardown": "docker compose down"}`
  (`copy` traz arquivos fora do git; `teardown` roda antes de remover).
- **Loop até passar:** paleta → "Loop: o agente trabalha até a verificação
  passar". Informe o comando que verifica (`cargo test`, `npm run build`;
  termine com `x8` para 8 voltas, o padrão é 5) e, se quiser, o pedido. Quando
  o agente para, o Duck roda a verificação na pasta do pane (pwsh, ou bash na
  distro do WSL). Falhou: o fim da saída volta para o agente como recado.
  Passou ou acabaram as voltas: aviso e registro na caixa de entrada. A aba
  mostra `⟳ 2/5`, `✓ 3/5` ou `✗ 5/5`. Quem decide que acabou é o comando, não
  o agente. Pela CLI: `duck cli loop-start --pane N --check "cargo test" --max 5 --task "..."`,
  `duck cli loops`, `duck cli loop-stop --pane N`.
- **Mapa dos agentes (`Ctrl+Shift+U`):** a orquestração como árvore. Cada
  agente, os panes que ele abriu pela API e os subagentes da sessão do Claude
  Code (lidos de `subagents/*.meta.json`), com estado ao vivo, plano e loop.
  Enter foca o pane; num subagente, mostra o pedido e a última resposta.
- **Caixa de entrada (`Ctrl+Shift+J` ou o sino ao lado do minimizar):** primeiro os
  agentes esperando aprovação, depois os últimos 60 avisos (extensões,
  agentes, loops), inclusive os que chegaram com a janela fechada. O número no
  sino são os não lidos (vermelho quando um agente espera).
- **Agent Manager (`Ctrl+Shift+A`):** grade com a tela de cada agente
  atualizando sozinha. Setas navegam, Enter foca, Ctrl+Y aprova, Ctrl+N nega
  e M deixa recado.
- **Progresso do plano:** o hook lê `TaskCreate`/`TaskUpdate` (ou
  `TodoWrite`) e mostra `3/7` na aba, no painel e na grade.
- **Revisão (`Ctrl+Shift+D`):** linhas alteradas do `git diff`. Enter comenta
  a linha, e "Enviar" manda todos os comentários juntos ao agente.
- **Colar print:** Ctrl+Shift+V com imagem no clipboard salva um PNG e cola o
  caminho; no WSL, o caminho vira `/mnt/c/...`.
- **Prévia da aba:** parar o mouse sobre a aba de um agente mostra o último
  pedido que você fez a ele, o passo do plano em andamento e quantos arquivos
  ele mexeu (`+linhas −linhas`), antes do fim da tela. A aba ganha o selo `12±`.
- **Arquivos mexidos:** o painel do agente (`Ctrl+Shift+I`) lista o que mudou
  no repo dele (git, a cada 5 s), as maiores mudanças primeiro; o clique abre
  a prévia do arquivo.
- **Melhor de N:** paleta → "Agentes: melhor de N". A mesma tarefa vai para N
  agentes (2 a 6), cada um numa worktree `<repo>-best-...` com porta própria,
  lado a lado num workspace. Com um comando de verificação (`3 cargo test`),
  cada um entra no loop até passar. "Agentes: comparar o melhor de N" é o
  **placar**: por candidato, a verificação (passou, falhou ou em andamento),
  o tamanho da mudança, o tempo trabalhando e os tokens desde a rodada,
  ordenados do melhor para o pior (passou primeiro, depois a menor mudança,
  o menor tempo e menos tokens), com ★ no primeiro. Enter num deles
  abre o diff, vai até o pane ou **escolhe**: commit do que ficou solto, merge
  na branch base e remoção das outras worktrees e branches.
- **Orçamento:** `token_budget` avisa (toast e barra) quando a soma de tokens
  das sessões passar do limite.

## Histórico, gravação e outros

- **Histórico:** todo comando de todos os panes (pwsh e bash/zsh do WSL) fica
  em `%LOCALAPPDATA%\duck\history.jsonl`, com pasta, exit, duração e pane;
  segredos viram `***`. `Ctrl+Shift+R` busca, e a seta → aceita a sugestão
  enquanto você digita.
- **Sticky scroll:** rolando a saída de um comando, o comando fica preso no
  topo do pane.
- **Portas:** `localhost:5173` na saída aparece na barra (`⇄ 5173`) e na
  paleta ("Abrir http://localhost:5173").
- **Gravação:** a paleta → "Gravar sessão" grava o pane em asciinema `.cast`
  (`%LOCALAPPDATA%\duck\recordings`). `duck play <arquivo> --speed 2`
  reproduz.
- **Imagens no terminal:** o Duck entende o protocolo de gráficos do kitty
  (`kitten icat`, `yazi`, `chafa -f kitty`), sixel (`img2sixel`, `chafa -f
  sixel`, `lsix`) e o `imgcat` do iTerm2. A imagem anda com o texto: rola,
  some com `clear` e sai quando o histórico descarta a linha. Por segurança, o
  modo arquivo do kitty (`t=f`) só lê arquivos de imagem e responde o mesmo
  erro para qualquer falha (um programa num servidor remoto não descobre quais
  arquivos você tem).
- **Popups:** `popups` na config (lazygit, git log, btop…) abrem num
  flutuante que some quando o comando sai.
- **SSH resiliente:** domínio `{ ssh = 'usuario@host', session = 'duck' }`
  roda `tmux new -A` no servidor. Se a rede cair, o pane reconecta sozinho no
  mesmo lugar e a sessão remota continua.

## Segurança

| Proteção | O que faz |
|---|---|
| OSC 52 | App (ou arquivo exibido com `cat`) escrevendo no clipboard **pede confirmação**; "Negar" vem primeiro. Ler o clipboard é sempre negado. |
| Colar com segurança | Texto com várias linhas ou comando perigoso (`sudo`, `rm -rf`, `curl … \| sh`, `iwr … \| iex`…) pede confirmação; caracteres de controle são removidos. |
| Texto do app | Título, notificações e caminhos sem caracteres de controle. |
| Links OSC 8 | Se o texto exibido não é o destino, o Duck mostra o destino real antes de abrir. |
| Escopo da API | Cada pane tem um token próprio. `api_scope = 'children'` limita um agente aos panes que ele criou; `'read'`, a só ler. |
| Ações de agente | Fechar pane alheio, digitar num agente trabalhando ou matar o server pedem OK na janela. |
| Auditoria | `%LOCALAPPDATA%\duck\audit.log`: tudo que agentes e scripts mandaram (a digitação da janela fica de fora). |
| Segredos | Tokens, chaves e `senha=` viram `***` no autosave/checkpoint; pane privado não grava texto. |
| Pipe | Primeira linha da conexão é um token que só o dono lê; outro usuário da máquina não manda texto para os seus shells. |
| Segredo na tela | Token com formato conhecido (`ghp_`, `github_pat_`, `sk-`, `AKIA`, `xox`, JWT, PAT do Azure DevOps, chave privada...) vira bolinhas na tela e gera um aviso (uma vez por token). Também sai das gravações. Paleta → "Segredos: mostrar" revela por 30 s. `secret_mask = false` desliga. |
| Leitura por agentes | O que um agente ou script lê de outro pane pela API (`read`, `last-output`, "corrigir com agente") chega com os segredos trocados por `***`. |
| Guarda de commit/push | `duck guard install` (ou paleta → "Git: instalar a guarda") põe `pre-commit`, `commit-msg` e `pre-push` no repo: barra segredo e as palavras de `guard.words` (nomes de cliente, de projeto) no diff, nos nomes de arquivo e nas mensagens. Hook que já existia continua rodando depois. `duck guard scan --all` procura no histórico inteiro. Passar por cima: `--no-verify` ou `DUCK_GUARD=off`. |

## Agentes

```powershell
duck cli list                                       # workspaces, abas, panes, agentes (JSON)
duck cli spawn --where right --cmd "claude"         # subagente num pane ao lado -> {"pane": 7}
duck cli send --pane 7 --text "rode os testes" --enter
duck cli wait --pane 7 --state blocked,done --timeout 900
duck cli read --pane 7 --lines 40                   # texto da tela (ou --all)
duck cli last-output --pane 7                       # saída + exit do último comando
duck cli last-failure --pane 7                      # último comando que falhou: texto, exit, saída
duck cli blocks --pane 7                            # todos os comandos do pane (texto, exit, duração)
duck cli history --cwd D:/projetos/app --limit 20    # histórico (de todos os panes)
duck cli queue --pane 7 --text "agora rode os testes"   # recado: entregue quando o agente parar
duck msg fedora "rode X e me diga Y"                 # para o agente de outro computador (abaixo)
duck fleet --agents 3 --cmd claude tarefas.txt      # fila: N agentes, uma tarefa por linha (dependencias abaixo)
duck run --cmd "npm test" --timeout 600             # sem janela (CI): imprime a saída, devolve o exit
duck mcp                                            # servidor MCP (stdio): duck_list/spawn/send/read/wait/last_output
```

**Mensagens entre computadores (`duck msg`):** o agente de um computador manda
texto para o agente de outro, sem copiar e colar. A conexão entre os dois Duck
é cifrada (Noise: X25519 + ChaCha20-Poly1305) e cada um reconhece o outro pela
chave pública. Funciona na rede local, entre o computador e as VMs, pela
Tailscale e, fora da rede, por um relay (`duck relay`), que só emenda as
conexões sem conseguir ler nada.

Para parear: **Ctrl+Shift+P > Computadores** nos dois. Enter em **desligado**
liga a escuta em todas as redes. Depois, num deles, **Procurar computadores**
(rede local, VMs e Tailscale) ou **Conectar por IP**, e **Conectar com ...**. As
duas telas mostram um número de 9 dígitos: aceite só se for o mesmo. Ou gere um
**convite** de um lado (vale 10 min, uma vez) e use do outro: conecta sem
aprovação. O painel também mostra pedidos pendentes, firewall bloqueando a
porta, versão de cada pareado, conversas abertas, e tem **Diagnosticar**. O
mesmo pelo terminal:

```powershell
duck peer find                   # rede local, VMs e Tailscale
duck peer connect 192.168.0.7    # pede conexão, mostra o número e espera o aceite
duck peer invite                 # convite (lá: duck peer join '<convite>')
duck peer list                   # pareados: online, versão, cifrado
duck peer doctor fedora          # o que falta para falar com o fedora (e ele com este)
duck peer sessions fedora        # agentes abertos lá
duck msg fedora "texto"          # ou: Get-Content x.txt | duck msg fedora
duck msg fedora/MinhasCompras "texto"        # para a aba MinhasCompras de lá (= --to MinhasCompras)
duck msg fedora --conv 4929def2 "resposta"   # continua a conversa
duck send-file fedora build.zip  # até 64 MB; lá vai para Downloads/Duck
duck relay --listen 0.0.0.0:7879 --secret S  # relay num servidor que os dois alcançam
```

A mensagem vai para o agente da conversa. Se for a primeira, vai para o
agente do pane aberto na janela de lá. Com `fedora/<aba>` (ou `--to`), vai
para o agente cujo nome da aba, título, pasta ou número do pane bate com o
texto: parte do nome basta, e acentos e os símbolos do título (◐, ✳) não
contam. Se não achar ou achar mais de um, o erro lista os agentes abertos lá.
Pela janela: **Ctrl+Shift+P > Mandar mensagem para um agente de outro
computador** lista as abas com agente de todos os computadores; Enter escreve a
mensagem. Para um alvo que não muda, dê um nome fixo à aba (duplo clique). O usuário de lá aprova antes da
entrega (`trust = true` entrega direto). Um agente não aprova pela API. A
entrega espera o agente parar. A resposta volta para o pane que mandou.
Segredos conhecidos saem mascarados. Depois de `max_hops` mensagens na mesma
conversa, o Duck recusa e pede o usuário; no painel dá para encerrar uma
conversa. Um pareado pode ter vários endereços (casa, VPN, relay): o Duck tenta
na ordem e aprende os novos sozinho.
Dois usuários logados no mesmo computador, cada um com o seu Duck: quem chega
depois acha a porta ocupada, escuta na próxima livre (até quatro acima, ex.:
7879) e, sem `peer.name` na config, se apresenta como `maquina-usuario`. O
`duck peer doctor` e o painel mostram a porta reserva; a busca testa a faixa toda.
À mão, no `~/.duck-local.lua`: `config.peer = { listen = '0.0.0.0:7878', relay = 'host:7879' }` e
`config.peers = { nome = 'ip:7878,relay:host:7879' }` (a chave de cada um fica no cofre).

**Fila com dependências (`duck fleet`):** cada linha do arquivo pode ter um
id, dependências e uma verificação:

```text
[api]  check:"cargo test"  Criar o endpoint /faturas
[tela] after:api           Ligar a tela no endpoint
[docs] after:api,tela      Documentar
```

A tarefa só começa quando as de `after` passaram. Com `check`, o agente
trabalha em loop até o comando passar (até 5 voltas); sem `check`, passou =
o agente parou. Tarefa que depende de uma que falhou é pulada. No fim sai o
resumo (passou / falhou / pulada) e o exit é 0 só se tudo passou.

Para usar por MCP no Claude Code: `claude mcp add duck -- D:\Tools\Duck\bin\duck.exe mcp`.

**Estado do agente:**

1. **Hook** (o mais preciso): `duck install --hooks <settings.json>`.
   - `UserPromptSubmit` e `PreToolUse` → `working`;
   - `Notification` → `blocked`;
   - `Stop` → `done`.

   O hook também guarda o `session_id` (para o checkpoint) e os tokens de
   contexto da última resposta, que aparecem no painel.

   **Codex, Gemini CLI e Kiro CLI** também têm hooks:
   `duck install --agent-hooks` instala nos que estiverem na máquina (o
   instalador do Duck já roda junto com os hooks do Claude). Fica em
   `~/.codex/hooks.json`, no `hooks` do `~/.gemini/settings.json` e em
   `~/.kiro/hooks/duck.json`; os seus hooks continuam lá.
   - Pedido de aprovação → `blocked`: `PermissionRequest` (Codex e Kiro),
     `Notification` do tipo `ToolPermission` (Gemini);
   - fim do turno → `done`: `Stop` (Codex e Kiro), `AfterAgent` (Gemini).
   - O Codex pede para confiar nos hooks novos uma vez: `/hooks` dentro dele.
   - Ao restaurar, cada um volta pela sessão dele: `codex resume <id>`,
     `gemini --resume <id>`, `kiro-cli chat --resume`.
   - `duck doctor` mostra se os hooks estão em cada agente instalado.
   **Política de permissão por projeto** (na `~/.duck.lua`):

   ```lua
   agent_policy = {
     { path = "~/Projetos/duck", allow = { "Bash(cargo test*)", "Read(*)" }, deny = { "Bash(git push*)" } },
     { path = "*", deny = { "Bash(rm -rf*)" } },
   }
   ```

   Quando o agente pede permissão, o hook do Duck responde por você: `allow`
   aprova sem perguntar, `deny` nega com o motivo, e sem regra que case ele
   pergunta como sempre. Vale para Claude Code, Codex e Kiro; no Gemini só o
   `deny` (ele não deixa um hook aprovar). O shell de qualquer agente casa
   como `Bash(...)`.
   - A política só vem da sua config, nunca de um arquivo do repositório:
     um projeto baixado não consegue se autoaprovar.
   - `deny` sempre vence `allow`.
   - `allow` nunca vale para comando composto (`;`, `&&`, `|`, `$(`, crase,
     redirecionamento, quebra de linha): `git status; rm -rf ~` não passa
     por `Bash(git status*)`, e cada parte passa pelo `deny`.
   - A decisão aparece no painel do agente ("permitido/negado pela política
     do Duck"). Os hooks do Claude precisam do evento `PermissionRequest`:
     rode o `duck install --hooks` de novo depois de atualizar.

   **Linha do tempo (Ctrl+Z para agentes):** a cada passo do agente (o
   pedido, antes de cada ferramenta, o fim do turno), o Duck tira uma foto da
   pasta do projeto. Vale para qualquer agente com os hooks do Duck e pega
   tudo o que mudou no disco, não só as edições pela ferramenta do agente:
   `sed -i`, `npm install`, um script que apaga arquivos.
   - `duck timeline`: os passos da sessão mais recente deste repositório,
     com o que rodou e o tamanho da mudança. `--sessions` lista as sessões,
     `--session S` escolhe uma.
   - `duck rewind N`: volta a pasta para como estava depois do passo N
     (`0` é o ponto de partida). Antes ele tira uma foto, então voltar também
     se desfaz (a mensagem diz o número).
   - `duck rewind --undo N`: desfaz só o passo N, mantendo o que veio depois
     (merge de três vias; se um passo seguinte mexeu nos mesmos trechos, ele
     avisa e nada muda).
   - Na janela: `Ctrl+Shift+Y` mostra os passos do agente do pane, e Enter
     num passo abre o diff, "voltar para depois deste passo" e "desfazer só
     este passo" (os dois pedem confirmação). "Bifurcar daqui" cria uma
     worktree com a pasta exatamente como estava naquele passo e sobe um
     agente novo nela, para tentar outro caminho sem perder o atual.
   - As fotos ficam em refs escondidos do git (`refs/duck/timeline/…`), num
     índice próprio: a sua branch, o `HEAD` e o staging não mudam. Os commits
     que o agente fez continuam; voltar mexe só nos arquivos.
   - Voltar devolve os bytes exatos: as fotos ignoram `.gitattributes`,
     `autocrlf` e filtros (Git LFS não roda). Precisa de git 2.42 ou mais novo.
   - Fica de fora o que o `.gitignore` ignora e arquivo não rastreado com mais
     de 32 MB. Só em repositório git e só em pane do Duck. As 30 sessões mais
     recentes de cada repositório ficam guardadas.
   - Cada foto custa ~50 ms num projeto pequeno e ~130 ms com 30 mil
     arquivos. Se uma passar de 2 s, a linha do tempo se desliga naquele
     repositório (`duck doctor` mostra; apagar `.git/duck-timeline.off`
     religa). `timeline = false` desliga em tudo.

   **Relatório:** cada turno de agente fica registrado (tempo trabalhando,
   pasta, sessão e tokens) em `<dados>/agent-turns.jsonl`. `duck report`, ou
   "Agentes: relatório de tempo e tokens" na paleta, mostra por repositório os
   últimos 7 dias contra a semana anterior. O tempo esperando você (aprovação,
   pergunta) não conta. Tokens só do Claude Code, que é o único com o
   transcript num formato conhecido.
2. **Automático** (qualquer agente, inclusive no WSL): processo do pane ou
   spinner no título. O estado vem da tela: prompt de permissão → `blocked`,
   saída recente → `working`.

## Persistência e estabilidade

- Cada pane tem um `duckw ptyhost` dono do ConPTY. O server pode cair:
  - os shells continuam rodando;
  - o server novo reconecta e remonta abas e splits a partir de `live.json`;
  - o host devolve os últimos 256 KB de saída para refazer a tela.
- O autosave grava, a cada 5 min, todos os workspaces e as sessões de agente
  (checkpoint). Depois de um reboot, a janela oferece restaurar, e o
  restaurar roda `claude --resume <sessão>` com o perfil certo, inclusive no WSL.
- **Arquivar aba:** clique direito na aba → "Arquivar a aba" (ou `Ctrl+Shift+P` →
  "Arquivar a aba"). A aba é gravada em `state/arquivo/` (título, cor, splits, pasta
  de cada pane e a sessão do agente com o perfil) e fechada: o shell e o agente
  saem e a memória é liberada. `Ctrl+Shift+P` → "Abas arquivadas" lista as
  arquivadas (quando, workspace, pasta, perfil) com Restaurar e Apagar; restaurar
  reabre no workspace de origem e roda `claude --resume <sessão>`. O Claude Code
  apaga conversas antigas (30 dias por padrão, `cleanupPeriodDays`): a lista avisa
  a partir de 25 dias. Pela CLI: `duck cli archive-tab [--index N]`,
  `duck cli archived`, `duck cli unarchive --name <nome>`, `duck cli delete-archived --name <nome>`.
- Panic numa conexão ou num pane fica registrado em
  `%LOCALAPPDATA%\duck\server.log` e não derruba o resto.
- Se a GPU for perdida (driver reiniciou), a janela se recria.
- O scrollback tem teto em memória por pane (`scrollback_mb`).
- No Windows, cada pane novo relê o PATH e as variáveis do registro (do
  usuário e da máquina) e junta com o que herdaria do server. Um programa
  instalado com o Duck aberto (gemini, node, um SDK) aparece na próxima aba
  sem reiniciar nada. As abas já abertas ficam como estão. Se a leitura falhar,
  a aba abre com o env herdado. Desliga com `refresh_env = false`.
- Um pane despejando saída sem parar não trava a janela: o intervalo entre
  frames se adapta.

## Personalização (`~/.duck.lua`)

`duck init` cria o arquivo a partir de [`duck.example.lua`](../duck.example.lua),
a referência comentada. Salvar recarrega na hora. Ajustes da máquina e a tela
de configurações (`Ctrl+,`) gravam em `~/.duck-local.lua`.

A tela de configurações mostra o valor atual de cada opção, em seções
(Aparência, Fonte, Terminal, Agentes, Segurança, Atualização). Enter liga e
desliga ou passa para a próxima opção, `←`/`→` ajustam no lugar e a busca
filtra por nome ou seção. A mudança vale na hora. O que não está na tela
(domínios, atalhos, regras de abas, `agent_policy`…) fica no `~/.duck.lua`:
o último item abre o arquivo no editor.

- **Temas:** 5 embutidos, ou qualquer tema do Ghostty/WezTerm em
  `~/.duck/themes/<nome>`. Com `theme = { dark = …, light = … }`, segue o
  claro/escuro do Windows.
- **Fundo:** cor, Acrylic/Mica, opacidade, gradiente (`background.gradient`)
  ou imagem (`background.image`).
- **Shader de pós-processamento:** `shader = 'arquivo.wgsl'`, com
  `fn effect(uv, time, size) -> vec4<f32>`, que pode ler a tela com
  `scene(uv)`. Exemplo de scanlines CRT:
  ```wgsl
  fn effect(uv: vec2<f32>, time: f32, size: vec2<f32>) -> vec4<f32> {
      let c = scene(uv);
      return vec4(c.rgb * (0.9 + 0.1 * sin(uv.y * size.y * 3.14159)), c.a);
  }
  ```
- **Perfis:** domínios com fundo e cor de aba próprios (produção em
  vermelho). Também há cor de aba por regra (`tab_rules`) e manual (paleta).
- **Barra:** a barra e os títulos são funções Lua (`status`, `tab_title`).
- **Atalhos e modos:** `keys` e `key_tables`; a ação pode ser nativa ou uma
  função Lua.
- **Layouts:** layouts declarativos (`layouts`) abrem um workspace pronto.
  Também há workflows com parâmetros (`workflows`, `{{nome:padrão}}`).
- **Eventos:**
  - handlers Lua em `on = { ['attention'] = function(ev, win) … end }`;
  - comandos externos em `hooks = { ['command-finished'] = '…' }`.
- **Plugins Lua:** `require 'nome'` acha `~/.duck/plugins/nome.lua`.
  Instale com `duck plugin add <url-git>`.
- **Plugins WebAssembly** (`~/.duck/plugins/*.wasm` ou `.wat`), em qualquer
  linguagem que compile para wasm32:
  - isolados, sem disco, rede ou processos;
  - com limite de instruções por evento.

  ABI:

  | Lado | Função |
  |---|---|
  | exporta | `memory` |
  | exporta | `duck_alloc(len) -> ptr` |
  | exporta | `duck_on_event(ptr, len)`, que recebe o evento em JSON |
  | importa | `duck.request(ptr, len)`: `{"cmd": …}` vai ao server, `{"action": …, "args": […]}` roda uma ação da janela |
  | importa | `duck.log(ptr, len)` |

  Exemplo mínimo: o teste `plugin_requests` em `src/plugins.rs`.

## Arquitetura

```
duckw (janela) ─┐                         ┌─ duckw ptyhost ── ConPTY ── pwsh
duck cli / mcp ─┼─ named pipe + token ─ duckw server ─┼─ duckw ptyhost ── ConPTY ── wsl/claude
plugins WASM ────┘   (frames por diferença) │ parser VT, layout, agentes,   └─ … (sobrevivem ao server)
                                            │ autosave, live.json, hooks, auditoria
```

| Peça | Escolha |
|---|---|
| Janela / input | winit |
| Render | wgpu (DX12) + glyphon; retângulos, imagem e pós-processamento por pipelines próprios |
| Parser VT | alacritty_terminal (com synchronized output) |
| PTY | portable-pty (ConPTY), um processo host por pane |
| Config / plugins | mlua (Lua 5.4) · wasmi (WebAssembly) |
| IPC | local socket (named pipe) + JSON por linha |

Código:

| Arquivo | Conteúdo |
|---|---|
| `src/server.rs` | mux |
| `src/ptyhost.rs` | dono do shell |
| `src/gui.rs` | janela |
| `src/render.rs` | GPU |
| `src/config.rs` | Lua |
| `src/plugins.rs` | WASM |
| `src/cli.rs` | CLI, hook, `doctor`, `run`, `fleet`, `mcp`, `view` |
| `src/proto.rs` | transporte |
| `src/shell/` | shell integration |

Testes: `cargo test` (23).

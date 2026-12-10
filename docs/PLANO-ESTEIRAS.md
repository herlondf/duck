# Extensão "Esteiras": plano

O Duck passa a ser o terminal com capacidade de esteira: ele agenda, configura e mostra as esteiras de agentes do
usuário (MinhaSuite, Monde, TOTVS). O **motor** de cada esteira continua fora do Duck, no repo dela (`bin/esteira`):
triagem, implementação, revisão, PR, worktrees e estado de cada card. O Duck só chama e lê.

Hoje cada esteira roda por um timer do systemd do usuário (`esteira.timer`, `esteira-monde.timer`) e usa o Duck só
para abrir uma aba por card. Com a extensão, o agendamento sai do systemd e vai para o **server do Duck** (as
extensões rodam no server, sem depender da janela, como a extensão Rotinas), e o Duck vira portátil (Linux e
Windows, sem systemd).

## Perfis

Um arquivo por esteira em `~/.duck/esteiras/<id>.toml`:

```toml
title = "MinhaSuite"
workspace = "ms-esteira"                     # onde as abas dos cards abrem
motor = "~/Projetos/minhasuite/minha-infra/esteira/bin/esteira-seguro"
cwd = "~/Projetos/minhasuite"
every = "2m"                                 # intervalo do despachante
claude_profile = "~/.claude"                 # só para mostrar; quem escolhe a conta é o motor (esteira conta)
enabled = true
```

Perfis iniciais: `ms` (MinhaSuite), `monde` (`~/Projetos/esteira-monde/esteira/bin/esteira-seguro`, workspace
`monde-esteira`, cwd `~/Projetos/monde`) e `totvs` (quando existir, workspace `totvs-esteira`).

## O que a extensão faz

1. **Agenda:** a cada `every`, roda `<motor> despachar` no cwd do perfil (um por vez por perfil; se o anterior ainda
   está rodando, pula). Substitui os timers do systemd, que são desligados quando a extensão assume o perfil.
2. **Lê o estado:** `<motor> status --json` (só arquivos locais, nenhuma chamada à API do GitHub). Campos: `conta`,
   `conta_ate`, `pausa_ate`, `uso` (5h e semana), `paralelo`, `rodando` (card e tipo), `colunas` (cards por coluna),
   `travados` (url, título, coluna), `gasto_hoje_usd`, `quadro_em`.
3. **Mostra:** uma view por esteira no painel lateral: cards por coluna, o que está rodando, os travados (cada um
   abre a issue), conta e uso, pausa. Card travado vira item da caixa de entrada (`notify`).
4. **Controla:** ligar e desligar o perfil, pausar até um horário, "rodar agora", e atalhos para os comandos do motor
   (`esteira conta`, `esteira paralelo`), que continuam valendo pelo terminal.
5. **Resumo:** o resumo das 21h (hoje `esteira-resumo.timer`) vira agenda da extensão: `<motor> resumo --auto`.

## O que não muda

- O motor de cada esteira, o estado em `~/.local/state/esteira*` e as worktrees.
- As abas dos cards: o motor continua abrindo pelo `duck cli spawn --workspace <workspace>`.
- Sem o Duck no ar, nada agenda (antes o systemd agendava mesmo com o Duck fechado). O server do Duck sobe no login;
  se precisar de garantia sem login gráfico, o perfil pode continuar com o timer do systemd (`enabled = false` na
  extensão).

## Fases

1. Motor: `status --json` e foto do quadro (feito em 10/12/2026 na MinhaSuite e na Monde).
2. Extensão `extensions/esteiras` (TypeScript, no molde da `rotinas`): perfis, agendador e `status --json`; desligar
   os timers do systemd dos perfis migrados.
3. View no painel, notificação dos travados e controles.
4. Resumo diário pela extensão e o perfil da TOTVS.

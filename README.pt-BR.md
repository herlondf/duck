<p align="center"><img src="assets/duck.png" width="96" alt="Duck"></p>

<h1 align="center">Duck</h1>

<p align="center"><b>O terminal para trabalhar com agentes de IA.</b><br>
Veja todos os agentes, aprove de qualquer aba e desfaça qualquer passo deles.</p>

<p align="center">
<a href="https://github.com/herlondf/duck/releases/latest"><img src="https://img.shields.io/github/v/release/herlondf/duck?label=release" alt="release"></a>
<img src="https://img.shields.io/badge/Windows%20·%20Linux%20·%20macOS-informational" alt="plataformas">
<img src="https://img.shields.io/badge/licen%C3%A7a-MIT-green" alt="MIT">
· <a href="README.md">Read in English</a>
</p>

<p align="center"><img src="docs/img/agents.png" alt="Quatro agentes no Duck: um pedindo aprovação, dois trabalhando, um pronto, com o painel dos agentes aberto"></p>

O Duck é um terminal com GPU e multiplexador embutido. Ele funciona com os
agentes que você já usa no terminal (**Claude Code, Codex, Gemini CLI,
Kiro**) e deixa todos visíveis e controláveis. Os shells continuam rodando
quando a janela fecha.

## Por que o Duck

### Ctrl+Z para agentes

Cada passo do agente fica guardado: o pedido, cada ferramenta, o fim do
turno. **`Ctrl+Shift+Y`** lista os passos. Num passo você pode ver o diff,
voltar a pasta para como estava depois dele, desfazer só ele mantendo o que
veio depois, ou **bifurcar dali** numa worktree nova com outro agente.

Pega tudo o que mudou no disco, não só as edições do agente: `sed -i`,
`npm install`, um script que apaga arquivos. Funciona com qualquer agente, e
a sua branch, o `HEAD` e o staging não mudam.

<p align="center"><img src="docs/img/timeline.png" alt="Linha do tempo: os passos do agente com o tamanho de cada mudança"></p>

### Todos os agentes num olhar

- **Estado em cada aba:** ▲ pedindo aprovação, ◉ trabalhando, ✓ pronto.
- **Aprove ou negue sem trocar de aba**, pelo aviso no canto ou pelo painel
  dos agentes (`Ctrl+Shift+I`).
- **Fila de recados:** o recado espera e é entregue quando o agente para.
- **Política por projeto** (`agent_policy`): aprova ou nega os pedidos do
  agente conforme a pasta e o comando.

### Agentes lado a lado

- **Agente numa worktree:** branch, pasta e porta do servidor de
  desenvolvimento próprias.
- **Melhor de N:** a mesma tarefa vai para vários agentes ao mesmo tempo. Um
  **placar** ordena os candidatos pela sua verificação (os testes), pelo
  tamanho da mudança, pelo tempo e pelos tokens. Você escolhe o vencedor e
  ele entra na sua branch.
- **Loop até passar:** quando o agente para, o Duck roda os testes e devolve
  a falha até passar.
- **Relatório:** tempo e tokens por projeto, semana a semana (`duck report`).

### Nada se perde

- **Os shells sobrevivem:** cada um roda num processo próprio. Fechar a
  janela, ou até o servidor cair, não os derruba.
- **Depois de reiniciar:** voltam os workspaces, as abas, os splits e as
  conversas dos agentes (`claude --resume`, `codex resume`…).

### Rápido e bonito

- **Desenhado na GPU:** cerca de 12 mil linhas/s de saída; a janela abre em
  menos de 100 ms.
- **Imagens dentro do terminal:** kitty graphics, sixel e iTerm2.
- **Blocos de comando:** cada comando mostra o código de saída e a duração.
- **Visual:** 22 temas, abas em pílula, panes como cartões e uma paleta que
  busca também abas, histórico e arquivos.
- **Tela de configurações** que mostra o valor atual de cada opção e aplica a
  mudança na hora (`Ctrl+,`).
- **Config em Lua**, plugins WASM, uma CLI e um servidor MCP, para os agentes
  controlarem o terminal.

<p align="center"><img src="docs/img/settings.png" alt="Tela de configurações com interruptores e valores separados por seção"></p>

### Seguro por padrão

- Um token que aparece na tela é mascarado, inclusive nas gravações e no que
  os agentes leem.
- `duck guard install` barra segredos nos commits.
- As atualizações são assinadas (Ed25519) e só instalam depois que a
  assinatura é conferida.

## Instalar

```sh
# Linux (x86_64, ARM64) e macOS (Apple Silicon)
curl -fsSL https://raw.githubusercontent.com/herlondf/duck/main/get.sh | sh
```

```powershell
# Windows 10/11 (PowerShell 7)
irm https://raw.githubusercontent.com/herlondf/duck/main/get.ps1 | iex
```

A primeira instalação mostra uma lista curta (hooks dos agentes, integração
com o shell, abrir com o sistema…). Com `--yes` (`-Yes` no Windows), aceita o
padrão. Depois disso, o Duck se atualiza sozinho num momento tranquilo, sem
agente trabalhando. Para compilar do código, veja o
[playbook](docs/PLAYBOOK.pt-BR.md).

Depois rode `duck` para abrir a janela, ou `duck doctor` para conferir a
instalação; cada problema vem com o comando que resolve.

## Primeiras teclas

| Tecla | Ação |
|---|---|
| `Ctrl+Shift+P` | Paleta: comandos, abas, sessões, histórico, arquivos |
| `Ctrl+Shift+I` | Painel dos agentes: todos, aprovar, fila |
| `Ctrl+Shift+Y` | Linha do tempo: diff, voltar, desfazer ou bifurcar um passo |
| `Ctrl+Shift+N` | Novo agente (também numa worktree própria) |
| `Alt+\` / `Alt+-` | Dividir à direita / abaixo |
| `Ctrl+,` | Configurações |
| `Ctrl+Shift+/` | Todos os atalhos |

## Documentação

- [Guia completo](docs/GUIDE.pt-BR.md): cada opção de instalação, as
  atualizações, as plataformas, os recursos de agente em detalhe, o celular,
  as extensões e a comparação com outros terminais.
- [Playbook](docs/PLAYBOOK.pt-BR.md): instalação, cada extensão, solução de
  problemas.
- [Manual completo](docs/MANUAL.pt-BR.md): cada tecla, a CLI, os recursos de
  agente, segurança e a arquitetura.
- [Escrever extensões](docs/EXTENSIONS.md) · [Segurança](SECURITY.md) ·
  [Exemplo de config](duck.example.lua)

## Créditos e licença

Emulação do terminal: [alacritty_terminal](https://github.com/alacritty/alacritty);
desenho: [wgpu](https://wgpu.rs) e [glyphon](https://github.com/grovesNL/glyphon).
Fonte embutida: JetBrains Mono (OFL 1.1) com os ícones do [Nerd Fonts](https://www.nerdfonts.com).
Inspirado no WezTerm, Warp, Ghostty, kitty, Zellij e Wave.

MIT, veja [LICENSE](LICENSE). A fonte embutida segue a licença dela
([fonts/OFL.txt](fonts/OFL.txt)).

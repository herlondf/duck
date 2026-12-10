// Extensao "Esteiras": o Duck agenda e mostra as esteiras de agentes do usuario.
// O motor de cada esteira fica fora do Duck (bin/esteira no repo dela); aqui so se
// chama o despachante no intervalo do perfil e se le `status --json` (arquivos
// locais, sem API) para mostrar cards por coluna, o que roda e os travados.
//
// Um perfil por esteira em ~/.duck/esteiras/<id>.toml ("chave = valor" por linha):
//
//   title = "MinhaSuite"
//   workspace = "ms-esteira"
//   motor = "~/Projetos/minhasuite/minha-infra/esteira/bin/esteira-seguro"
//   cwd = "~/Projetos/minhasuite"
//   every = "2m"
//   resumo = "21:00"                  (opcional: roda `<motor> resumo --auto` uma vez por dia)
//   quadro = "https://github.com/orgs/minhasuite/projects/1"   (opcional: botao "Quadro")
//   enabled = true
//
// Plano: docs/PLANO-ESTEIRAS.md.

import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { spawn, execFile } from "node:child_process";
import { duck, run, Item, Section } from "./duck";

const DIR = path.join(os.homedir(), ".duck", "esteiras");
const STATE = path.join(DIR, ".estado.json");

type Perfil = {
  id: string; file: string; title: string; workspace: string; motor: string; cwd: string;
  everyMs: number; resumo?: string; quadro?: string; enabled: boolean; error?: string;
};
type Status = {
  conta: string; conta_ate: number | null; pausa_ate: number | null;
  uso: { cinco_horas: number | null; semana: number | null; lido_em: number | null };
  paralelo: number; rodando: { card: string; tipo: string }[]; colunas: Record<string, number>;
  travados: { url: string; titulo: string; status: string }[]; quadro_em: number; gasto_hoje_usd: number;
};
type Estado = { last: Record<string, number>; paused: Record<string, boolean>; resumo: Record<string, string>;
  ultimo: Record<string, { at: number; ok: boolean; out: string }> };

let perfis: Perfil[] = [];
let estado: Estado = { last: {}, paused: {}, resumo: {}, ultimo: {} };
const rodando = new Set<string>();
const status = new Map<string, Status>();
const travadosVistos = new Map<string, Set<string>>();

const expand = (p: string) => p.replace(/^~(?=\/|$)/, os.homedir());

function loadState(): void {
  try { estado = { ...estado, ...JSON.parse(fs.readFileSync(STATE, "utf8")) }; } catch { /* primeira vez */ }
}
function saveState(): void {
  fs.mkdirSync(DIR, { recursive: true });
  fs.writeFileSync(STATE, JSON.stringify(estado));
}

function parseEvery(s: string): number {
  const m = /^(\d+)\s*(s|m|h)?$/.exec(s.trim());
  if (!m) return 120_000;
  return Number(m[1]) * ({ s: 1000, m: 60_000, h: 3_600_000 } as Record<string, number>)[m[2] ?? "m"];
}

function scan(): void {
  fs.mkdirSync(DIR, { recursive: true });
  perfis = fs.readdirSync(DIR).filter((f) => f.endsWith(".toml")).sort().map((f) => {
    const file = path.join(DIR, f);
    const kv: Record<string, string> = {};
    for (const l of fs.readFileSync(file, "utf8").split("\n")) {
      const m = /^\s*([\w-]+)\s*=\s*(.+?)\s*$/.exec(l);
      if (m && !l.trim().startsWith("#")) kv[m[1]] = m[2].replace(/\s+#.*$/, "").replace(/^"(.*)"$/, "$1");
    }
    const p: Perfil = {
      id: f.replace(/\.toml$/, ""), file, title: kv.title ?? f, workspace: kv.workspace ?? "",
      motor: expand(kv.motor ?? ""), cwd: expand(kv.cwd ?? os.homedir()), everyMs: parseEvery(kv.every ?? "2m"),
      resumo: kv.resumo, quadro: kv.quadro, enabled: (kv.enabled ?? "true") !== "false",
    };
    if (!p.motor || !fs.existsSync(p.motor)) p.error = `motor não encontrado: ${kv.motor ?? "(vazio)"}`;
    return p;
  });
}

function rodar(p: Perfil, args: string[], timeoutMs: number): Promise<{ ok: boolean; out: string }> {
  return new Promise((resolve) => {
    let out = "";
    const env = { ...process.env, PATH: `${os.homedir()}/.local/bin:${os.homedir()}/bin:/usr/local/bin:/usr/bin:/bin` };
    const child = spawn(p.motor, args, { cwd: p.cwd, env, stdio: ["ignore", "pipe", "pipe"] });
    const t = setTimeout(() => child.kill(), timeoutMs);
    child.stdout.on("data", (d) => { out += d; });
    child.stderr.on("data", (d) => { out += d; });
    child.on("error", (e) => { clearTimeout(t); resolve({ ok: false, out: e.message }); });
    child.on("close", (code) => { clearTimeout(t); resolve({ ok: code === 0 || code === 3, out: out.slice(-4000) }); });
  });
}

function lerStatus(p: Perfil): Promise<void> {
  return new Promise((resolve) => {
    execFile(p.motor, ["status", "--json"],
      { cwd: p.cwd, timeout: 30_000 }, (err, stdout) => {
        try { if (!err) status.set(p.id, JSON.parse(stdout.trim().split("\n").pop() || "{}")); } catch { /* fica o anterior */ }
        resolve();
      });
  });
}

async function despachar(p: Perfil): Promise<void> {
  if (rodando.has(p.id)) return;
  rodando.add(p.id);
  estado.last[p.id] = Date.now();
  saveState();
  render();
  const r = await rodar(p, ["despachar"], 10 * 60_000);
  estado.ultimo[p.id] = { at: Date.now(), ok: r.ok, out: r.out };
  saveState();
  rodando.delete(p.id);
  if (!r.ok) duck.log(`${p.id}: despachar falhou: ${r.out.slice(-500)}`);
  await lerStatus(p);
  avisarTravados(p);
  render();
}

function avisarTravados(p: Perfil): void {
  const s = status.get(p.id);
  if (!s) return;
  const antes = travadosVistos.get(p.id);
  const agora = new Set(s.travados.map((t) => t.url));
  if (antes) {
    for (const t of s.travados) {
      if (!antes.has(t.url)) {
        duck.notify({ title: `${p.title}: card travado`, body: t.titulo, item: `${p.id}|card|${t.url}`, color: "blocked",
          actions: [{ id: "open", title: "Abrir", primary: true }] });
      }
    }
  }
  travadosVistos.set(p.id, agora);
}

async function tick(): Promise<void> {
  scan();
  const agora = new Date();
  for (const p of perfis) {
    if (p.error || !p.enabled || estado.paused[p.id]) continue;
    if (Date.now() - (estado.last[p.id] ?? 0) >= p.everyMs) void despachar(p);
    if (p.resumo && /^\d{1,2}:\d{2}$/.test(p.resumo)) {
      const [h, m] = p.resumo.split(":").map(Number);
      const hoje = agora.toISOString().slice(0, 10);
      if (estado.resumo[p.id] !== hoje && (agora.getHours() > h || (agora.getHours() === h && agora.getMinutes() >= m))) {
        estado.resumo[p.id] = hoje;
        saveState();
        void rodar(p, ["resumo", "--auto"], 5 * 60_000);
      }
    }
  }
}

const pct = (x: number | null | undefined) => (x == null ? "?" : `${Math.round(x * 100)}%`);
const hora = (t: number) => new Date(t * 1000).toLocaleTimeString("pt-BR", { hour: "2-digit", minute: "2-digit" });
const ago = (ms: number) => { const m = Math.round((Date.now() - ms) / 60000); return m < 1 ? "agora" : m < 60 ? `há ${m} min` : `há ${Math.round(m / 60)} h`; };
const ORDEM = ["Triagem", "Pronto para fazer", "Implementação", "Revisão", "PR aberto"];

function render(): void {
  const sections: Section[] = [];
  let totalRodando = 0;
  for (const p of perfis) {
    const s = status.get(p.id);
    const items: Item[] = [];
    let sub: string;
    let color: string | undefined;
    if (p.error) { sub = p.error; color = "blocked"; }
    else if (!p.enabled) { sub = "desligada (enabled = false)"; color = "muted"; }
    else if (estado.paused[p.id]) { sub = "pausada no Duck"; color = "muted"; }
    else if (s?.pausa_ate) { sub = `esperando até ${hora(s.pausa_ate)} (uso da conta ou limite do GitHub)`; color = "working"; }
    else if (rodando.has(p.id)) { sub = "despachando…"; color = "working"; }
    else sub = `despacho ${estado.ultimo[p.id] ? ago(estado.ultimo[p.id].at) : "ainda não rodou"}` +
      (estado.ultimo[p.id] && !estado.ultimo[p.id].ok ? " (falhou)" : "");
    if (s) {
      totalRodando += s.rodando.length;
      sub += ` · conta ${s.conta}${s.conta_ate ? ` até ${new Date(s.conta_ate * 1000).toLocaleDateString("pt-BR")}` : ""}` +
        ` · uso 5h ${pct(s.uso.cinco_horas)}, semana ${pct(s.uso.semana)} · ${s.paralelo} em paralelo`;
    }
    items.push({
      id: `${p.id}|perfil`, title: p.title, subtitle: sub, icon: p.error ? "warning" : "rocket", color,
      badge: s ? `${s.rodando.length} rodando` : undefined,
      actions: [
        { id: "run", title: "Despachar agora", primary: true },
        ...(estado.paused[p.id] ? [{ id: "resume", title: "Retomar" }] : [{ id: "pause", title: "Pausar" }]),
        ...(p.quadro ? [{ id: "board", title: "Quadro" }] : []),
        { id: "last", title: "Último despacho" },
        { id: "edit", title: "Editar perfil" },
      ],
    });
    if (s) {
      const cols = [...ORDEM.filter((c) => s.colunas[c]), ...Object.keys(s.colunas).filter((c) => !ORDEM.includes(c))];
      if (cols.length) items.push({ id: `${p.id}|colunas`, title: cols.map((c) => `${c} ${s.colunas[c]}`).join(" · "),
        subtitle: s.quadro_em ? `quadro lido ${ago(s.quadro_em * 1000)}` : undefined, icon: "list", color: "muted",
        actions: p.quadro ? [{ id: "board", title: "Quadro", primary: true }] : [] });
      for (const r of s.rodando) items.push({ id: `${p.id}|rodando|${r.card}`, title: r.card, subtitle: r.tipo,
        icon: r.tipo === "entrega" ? "pr" : r.tipo === "leve" ? "list" : "branch", color: "working" });
      for (const t of s.travados) items.push({ id: `${p.id}|card|${t.url}`, title: t.titulo, subtitle: `travado em ${t.status}`,
        icon: "warning", color: "blocked", actions: [{ id: "open", title: "Abrir", primary: true }] });
    }
    sections.push({ title: p.title, items });
  }
  if (!perfis.length) sections.push({ items: [{ id: "_novo", title: "Nenhuma esteira", subtitle: `crie um perfil .toml em ${DIR}`,
    icon: "rocket", actions: [{ id: "folder", title: "Abrir pasta", primary: true }] }] });
  duck.view("esteiras", sections);
  duck.status("esteiras", totalRodando ? `⚙ ${totalRodando}` : "", { view: "esteiras", color: "working" });
}

run({
  init() {
    duck.register([{ id: "esteiras", title: "Esteiras", icon: "rocket" }], [
      { id: "folder", title: "Esteiras: abrir pasta dos perfis" },
      { id: "run-all", title: "Esteiras: despachar todas agora" },
    ]);
    loadState();
    scan();
    for (const p of perfis) if (!p.error) void lerStatus(p).then(() => { avisarTravados(p); render(); });
    void tick();
    setInterval(() => void tick(), 15_000);
    // status --json só lê arquivos locais: barato o bastante para a visão ficar viva
    setInterval(() => { for (const p of perfis) if (!p.error) void lerStatus(p).then(render); }, 30_000);
  },
  viewOpen() { scan(); render(); },
  command(m) {
    if (m.command === "folder") duck.openUrl(DIR);
    if (m.command === "run-all") for (const p of perfis) if (!p.error && p.enabled) void despachar(p);
  },
  action(m) {
    if (m.action === "refresh") { scan(); for (const p of perfis) if (!p.error) void lerStatus(p).then(render); return render(); }
    if (m.action === "folder") return duck.openUrl(DIR);
    const [id, tipo, resto] = m.item.split("|");
    const p = perfis.find((x) => x.id === id);
    if (m.action === "open" && tipo === "card" && resto) return duck.openUrl(m.item.slice(`${id}|card|`.length));
    if (!p) return;
    if (m.action === "run") { duck.flash(`${p.title}: despachando`); return void despachar(p); }
    if (m.action === "pause") { estado.paused[p.id] = true; saveState(); return render(); }
    if (m.action === "resume") { delete estado.paused[p.id]; saveState(); return render(); }
    if (m.action === "board" && p.quadro) return duck.openUrl(p.quadro);
    if (m.action === "edit") return duck.openUrl(p.file);
    if (m.action === "last") {
      const u = estado.ultimo[p.id];
      return duck.detail({ title: `${p.title}: último despacho`, subtitle: u ? `${new Date(u.at).toLocaleString("pt-BR")} · ${u.ok ? "ok" : "falhou"}` : "",
        body: u?.out || "(sem saída)" });
    }
  },
});

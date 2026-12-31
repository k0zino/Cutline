import { useEffect, useRef, useState } from "react";
import { request, type Health, type ModelCatalog, type PiModel } from "./api";
import { Icon } from "./Icon";

const LOCAL = "local-codex";
const labels: Record<string, string> = {
  [LOCAL]: "ChatGPT · 本机 Codex", openai: "OpenAI", "google-ai-ultra": "Google AI Ultra",
  google: "Google Gemini", anthropic: "Anthropic", deepseek: "DeepSeek",
  "opencode-go": "OpenCode Go", opencode: "OpenCode Zen", openrouter: "OpenRouter",
  "kimi-coding": "Kimi Coding", "moonshotai-cn": "Moonshot AI 中国", "minimax-cn": "MiniMax 中国",
  zai: "Z.AI", "qwen-token-plan-cn": "通义千问 Token Plan", xai: "xAI", mistral: "Mistral", groq: "Groq",
};
const nameOf = (provider: string) => labels[provider] ?? provider;
const modelKey = (m: PiModel) => `${m.provider}/${m.id}`;
const messageOf = (e: unknown) => e instanceof Error ? e.message : "连接失败，请重试";

type Login = { id: string; controller: AbortController };
function cancelLogin(login: Login | null) {
  if (!login) return;
  login.controller.abort();
  void request("/api/accounts", { action: "cancel", id: login.id }).catch(() => {});
}

export function ModelSettings({ health, onHealth, onClose, pending, setPending }: {
  health: Health; onHealth: (value: Health) => void; onClose: () => void;
  pending: boolean; setPending: (value: boolean) => void;
}) {
  const [catalog, setCatalog] = useState<ModelCatalog>();
  const [local, setLocal] = useState<PiModel[]>([]);
  const [view, setView] = useState<"models" | "accounts" | "key" | "logout">(health.model_ready ? "models" : "accounts");
  const [provider, setProvider] = useState("deepseek");
  const [selected, setSelected] = useState(health.pi_provider ? `${health.pi_provider}/${health.model}` : "");
  const [thinking, setThinking] = useState(health.thinking_level ?? "high");
  const [notice, setNotice] = useState("");
  const [error, setError] = useState("");
  const [authorizing, setAuthorizing] = useState("");
  const login = useRef<Login | null>(null);
  const all = [...local, ...(catalog?.models ?? [])];
  const providers = [...new Set(all.map(m => m.provider))];
  const current = all.find(m => modelKey(m) === selected);
  const levels = current?.thinking_levels ?? catalog?.thinking_levels ?? [];
  const level = levels.includes(thinking) ? thinking : levels[0];
  const busy = pending || !!authorizing;
  const hasPi = catalog?.runtime === "pi";
  const direct = !hasPi && !current;
  const title = (id: string) => id === "openai" && catalog?.openai_auth === "oauth" ? "ChatGPT · Pi"
    : id === "openai" && catalog?.openai_auth === "api_key" ? "OpenAI API" : nameOf(id);

  useEffect(() => {
    const init = new AbortController();
    void (async () => {
      const next = await request<ModelCatalog>("/api/models", undefined, init.signal);
      if (health.runtime === "codex") {
        try {
          setLocal(await request<PiModel[]>("/api/codex/models", {}, init.signal));
        } catch (err) {
          if (init.signal.aborted) return;
          setError(messageOf(err));
          setView("accounts");
        }
      } else if (next.runtime === "responses" && !next.accounts.codex) {
        setView("models");
      }
      setCatalog(next);
      if (!health.model_ready && health.model) setNotice("原模型或登录方式已变化，请重新选择并保存。");
    })().catch(err => { if (!init.signal.aborted) setError(messageOf(err)); });
    return () => { init.abort(); cancelLogin(login.current); };
    // Opening the dialog loads the current account once. Changes below also
    // update the parent health without resetting unsaved model choices.
  }, []);

  function go(page: typeof view) {
    setView(page);
    setError("");
    setNotice("");
  }

  async function useLocal() {
    setPending(true);
    setError("");
    try {
      const models = await request<PiModel[]>("/api/codex/models", {});
      setLocal(models);
      setSelected(modelKey(models[0]));
      go("models");
    } catch (e) { setError(messageOf(e)); }
    finally { setPending(false); }
  }

  async function account(action: "login" | "logout" | "refresh", id: string, key?: string) {
    const op = { id: crypto.randomUUID(), controller: new AbortController() };
    const browser = action === "login" && !key;
    if (browser) { login.current = op; setAuthorizing(id); }
    else setPending(true);
    setError("");
    setNotice("");
    try {
      const body = action === "login" ? { action, id: op.id, provider: id, key }
        : action === "logout" ? { action, provider: id } : { action };
      const next = await request<ModelCatalog>("/api/accounts", body, op.controller.signal);
      const status = await request<Health>("/api/status", undefined, op.controller.signal);
      onHealth(status);
      setCatalog(next);
      const choices = next.models.filter(m => m.provider === id);
      if (action === "login") {
        if (!choices.length) {
          go("accounts");
          setError("登录已结束，Pi 暂未列出该提供商的模型。请刷新或检查授权。");
          return;
        }
        if (id === "openai" && next.openai_auth !== (key ? "api_key" : "oauth")) {
          go("accounts");
          setError("未能确认所选的 OpenAI 登录方式。请刷新连接，确认使用的是 ChatGPT 套餐或 API 密钥。");
          return;
        }
        setSelected(modelKey(choices.find(m => m.id === next.model) ?? choices.find(m => m.input.includes("image")) ?? choices[0]));
        go("models");
        setNotice(key ? "Pi 已保存密钥。首次对话时将验证模型权限。" : "已登录。选择模型后保存。");
      } else {
        if (![...local, ...next.models].some(m => modelKey(m) === selected)) {
          setSelected(next.provider ? `${next.provider}/${next.model}` : "");
        }
        go("accounts");
        if (action === "logout") setNotice(choices.length ? "已移除 Pi 保存的凭据。环境变量或其他本机配置仍提供模型。" : "已从 Pi 退出。");
        else setNotice("已刷新 Pi 模型。");
      }
    } catch (e) {
      if (!op.controller.signal.aborted) setError(messageOf(e));
    } finally {
      if (login.current === op) { login.current = null; setAuthorizing(""); }
      if (!browser) setPending(false);
    }
  }

  async function save(body: object) {
    setPending(true);
    setError("");
    try {
      onHealth(await request<Health>("/api/model", body));
      onClose();
    } catch (e) {
      setPending(false);
      setError(messageOf(e));
    }
  }

  const feedback = error ? <p className="form-error" role="alert">{error}</p>
    : notice && <p role="status">{notice}</p>;
  if (!catalog) return feedback || <p role="status">正在读取本机模型…</p>;
  const { browser, api_key: keys, codex } = catalog.accounts;

  if (authorizing) return <>
    <h3>{authorizing === "openai" ? "使用 ChatGPT 登录" : nameOf(authorizing)}</h3>
    <p role="status">请在系统浏览器完成授权。授权后会自动返回模型选择，等待时间最长 5 分钟。</p>
    <p>若没有打开浏览器，请取消后检查默认浏览器设置。请勿把授权链接或验证码发到对话里。</p>
    <div className="dialog-footer"><button type="button" onClick={() => cancelLogin(login.current)}>取消登录</button></div>
  </>;

  if (view === "logout") return <>
    <h3>退出 {title(provider)}？</h3>
    <p>将移除当前 Pi 配置目录中该提供商的凭据。共用此目录的 Pi 会话也会受影响。本机 Codex 的登录保持不变。</p>
    {feedback}
    <div className="dialog-footer">
      <button type="button" disabled={busy} onClick={() => go("accounts")}>取消</button>
      <button type="button" className="primary" disabled={busy} onClick={() => void account("logout", provider)}>确认退出</button>
    </div>
  </>;

  if (view === "key") return <form onSubmit={e => {
    e.preventDefault();
    const input = e.currentTarget.querySelector("input")!;
    const key = input.value.trim();
    if (!key || busy) return;
    input.value = "";
    void account("login", provider, key);
  }}>
    <label>提供商<select disabled={busy} value={provider} onChange={e => { setProvider(e.target.value); setError(""); }}>
      {keys.map(id => <option key={id} value={id}>{nameOf(id)}</option>)}
    </select></label>
    <label>API 密钥<input key={provider} type="password" required autoComplete="off" maxLength={4096}
      disabled={busy} placeholder={`输入 ${nameOf(provider)} 密钥`} /></label>
    <p>用量按提供商的 API 规则结算。密钥保存在本机 Pi 配置目录中。更换提供商时需要重新输入。</p>
    {providers.includes(provider) && <p>该提供商已有凭据。请先在「管理连接」中退出，再添加密钥。</p>}
    {feedback}
    <div className="dialog-footer">
      <button type="button" disabled={busy} onClick={() => go("accounts")}>返回</button>
      <button type="submit" className="primary" disabled={busy || providers.includes(provider)}>连接</button>
    </div>
  </form>;

  if (view === "accounts") {
    const connected = (id: string) => providers.includes(id);
    function row(id: string, name: string, hint: string, icon: "chat" | "open" | "settings" = "open") {
      const active = connected(id);
      return <div className="account-row" key={id}>
        <Icon name={icon} size={19}/>
        <button type="button" disabled={busy} onClick={() => {
          if (active) {
            setSelected(modelKey(all.find(m => m.provider === id && m.id === health.model) ?? all.find(m => m.provider === id)!));
            go("models");
          } else if (id === LOCAL) void useLocal();
          else void account("login", id);
        }}>
          <span>{active ? title(id) : name}<small>{active ? `已配置 · ${all.filter(m => m.provider === id).length} 个模型` : hint}</small></span>
          {active ? <Icon name="right" size={16} /> : <span>{id === LOCAL ? "使用" : "登录"}</span>}
        </button>
        {active && id !== LOCAL && <button className="plain" type="button" disabled={busy}
          onClick={() => { setProvider(id); go("logout"); }}>退出</button>}
      </div>;
    }
    return <>
      <div className="account-heading"><h3>连接提供商</h3>
        {hasPi && <button type="button" className="plain" disabled={busy} onClick={() => void account("refresh", "")}>刷新</button>}
      </div>
      {browser.includes("openai") && row("openai", "使用 ChatGPT 登录", "浏览器授权 · 使用 ChatGPT 套餐", "chat")}
      {codex && row(LOCAL, "使用本机 ChatGPT", "复用 Codex 登录 · 无需复制密钥", "settings")}
      {browser.includes("google-ai-ultra") && row("google-ai-ultra", "Google AI Ultra", "通过 Pi 授权 · 个人订阅或付费家庭管理员")}
      {browser.includes("google-ai-ultra") && !connected("google-ai-ultra") &&
        <p className="ultra-note">Google 试点至 2027-01-09。授权页应显示 Pi。Google 可能记录并审阅提示和回复，请勿发送敏感素材。</p>}
      {providers.filter(id => keys.includes(id) && !browser.includes(id)).map(id => row(id, title(id), ""))}
      {browser.filter(id => id !== "openai" && id !== "google-ai-ultra").map(id => row(id, title(id), "浏览器授权"))}
      {keys.length > 0 && <button type="button" className="account-add" disabled={busy} onClick={() => {
        setProvider(keys.find(id => !connected(id)) ?? keys[0]);
        go("key");
      }}><Icon name="plus" size={19}/>用 API 密钥连接其他提供商<Icon name="right" size={16}/></button>}
      {!hasPi && <p>使用 ChatGPT 浏览器登录、Google AI Ultra 或其他提供商需要安装 Pi 1.12.0 并重启 Cutline。</p>}
      {feedback}
      <div className="dialog-footer">
        <button type="button" className="plain" disabled={busy} onClick={() => go("models")}>{hasPi ? (all.length ? "选择模型" : "手动填写模型 ID") : "Responses API"}</button>
        <button type="button" disabled={busy} onClick={onClose}>关闭</button>
      </div>
    </>;
  }

  return <form onSubmit={e => {
    e.preventDefault();
    if (busy) return;
    const form = new FormData(e.currentTarget);
    if (current?.provider === LOCAL) {
      void save({ action: "codex", model: current.id, thinking_level: level });
    } else {
      const raw = String(form.get("model") ?? "").trim();
      const slash = hasPi ? raw.indexOf("/") : -1;
      void save({
        action: "set", provider: current?.provider ?? (slash > 0 ? raw.slice(0, slash) : undefined),
        model: current?.id ?? raw.slice(slash + 1), thinking_level: direct ? undefined : level,
        key: form.get("key") || "", image_model: form.get("image_model") || undefined,
      });
    }
  }}>
    <div className="account-heading">
      <h3>{current ? title(current.provider) : hasPi ? "本机 Pi" : "Responses API"}</h3>
      <button type="button" disabled={busy} onClick={() => go("accounts")}><Icon name="plus" size={16}/>管理连接</button>
    </div>
    {all.length > 0 && <label>对话模型
      <select required name="model_choice" value={current ? selected : hasPi ? "" : "responses"} onChange={e => setSelected(e.target.value)}>
        {hasPi ? <option value="" disabled>请选择模型</option> : <option value="responses">Responses API</option>}
        {providers.map(id => <optgroup key={id} label={title(id)}>
          {all.filter(m => m.provider === id).map(m => <option key={modelKey(m)} value={modelKey(m)}>
            {m.name || m.id}{m.input.includes("image") ? "" : "（无视觉）"}
          </option>)}
        </optgroup>)}
      </select>
    </label>}
    {direct && <>
      {health.runtime === "responses" && <p className="model-origin">{health.model_origin}</p>}
      <label>模型 ID<input name="model" autoComplete="off" spellCheck={false} maxLength={128} defaultValue={catalog.model} required /></label>
      <label>封面生图模型<input name="image_model" autoComplete="off" maxLength={128} defaultValue={health.image_model} required /></label>
      <label>API 密钥<input type="password" name="key" autoComplete="off" maxLength={4096}
        required={!health.model_ready && health.runtime === "responses"} placeholder={health.model_ready && health.runtime === "responses" ? "留空沿用当前密钥" : "输入密钥"} /></label>
      <p>此处填写的密钥仅保存在内存中，重启后恢复启动配置。</p>
    </>}
    {hasPi && !all.length && <label>模型 ID（provider/model）<input name="model" required autoComplete="off" spellCheck={false}
      maxLength={128} defaultValue={selected} placeholder="例如 opencode-go/deepseek-v4.1-flash" /></label>}
    {!direct && levels.length > 0 && <label>思考强度
      <select name="thinking_level" value={level} onChange={e => setThinking(e.target.value)}>
        {levels.map(l => <option key={l} value={l}>{l}</option>)}
      </select>
    </label>}
    {current?.provider === LOCAL ? <p>使用本机 Codex 的 ChatGPT 套餐，仅开放查看项目、看帧、转写和剪辑。恢复启动配置即可断开，不会退出 Codex。</p>
      : hasPi && <>
        <details className="optional-settings">
          <summary>封面 AI 底图设置（可选）</summary>
          <label>封面生图模型<input name="image_model" autoComplete="off" maxLength={128} defaultValue={health.image_model} /></label>
          <label>Images API 密钥<input type="password" name="key" autoComplete="off" maxLength={4096} placeholder="单独计费，留空沿用" /></label>
        </details>
        {current?.provider === "openai" && catalog.openai_auth === "api_key" && <p>当前使用 OpenAI API 密钥，按 API 规则计费。使用 ChatGPT 套餐可在「管理连接」里选择本机 ChatGPT，或退出 OpenAI API 后再登录。</p>}
        <p>Pi 可以读取文件。运行命令或写入文件时，会逐次征求同意。</p>
      </>}
    <p>对话可能向所选服务发送项目摘要、画面和台词。模型权限和额度以实际调用为准。</p>
    {feedback}
    <div className="dialog-footer">
      <button type="button" className="plain" disabled={busy} onClick={() => void save({ action: "reset" })}>恢复启动配置</button>
      <button type="button" disabled={busy} onClick={onClose}>取消</button>
      <button className="primary" type="submit" disabled={busy}>保存</button>
    </div>
  </form>;
}

"use strict";
const $ = (id) => document.getElementById(id);
const token = () => sessionStorage.getItem("tvs-admin") || "";
async function api(path, opts = {}) {
  const res = await fetch(path, {
    ...opts,
    headers: { authorization: `Bearer ${token()}`, "content-type": "application/json" },
  });
  if (!res.ok) throw new Error(`${res.status}`);
  return res.json();
}
async function refresh() {
  const { meta } = await api("/api/v1/status");
  $("status").textContent = meta
    ? `共 ${meta.groups} 组（family ${meta.family} / adult ${meta.adult} / unknown ${meta.unknown}），版本 ${meta.version}，更新于 ${new Date(meta.generated_at * 1000).toLocaleString()}`
    : "尚无快照（等第一次刷新）";
  const { tokens } = await api("/api/v1/tokens");
  $("tokens").replaceChildren(...tokens.map((t) => {
    const li = document.createElement("li");
    li.textContent = `#${t.id} ${t.masked} ${t.scope} ${t.label || ""}${t.revoked_at ? "（已吊销）" : ""} `;
    if (!t.revoked_at) {
      const btn = document.createElement("button");
      btn.textContent = "吊销";
      btn.onclick = async () => { if (confirm("吊销该 token？")) { await api(`/api/v1/tokens/${t.id}`, { method: "DELETE" }); refresh(); } };
      li.append(btn);
    }
    return li;
  }));
}
$("login-btn").onclick = async () => {
  sessionStorage.setItem("tvs-admin", $("admin-token").value.trim());
  try {
    await refresh();
    $("login").hidden = true;
    $("panel").hidden = false;
  } catch {
    sessionStorage.removeItem("tvs-admin");
    $("login-error").textContent = "登录失败（token 错误或限速）";
  }
};
$("issue-btn").onclick = async () => {
  try {
  const out = await api("/api/v1/tokens", {
    method: "POST",
    body: JSON.stringify({ scope: $("scope").value, label: $("label").value }),
  });
  $("issued").textContent = `token（只显示一次）：${out.token}\n` + out.urls.join("\n");
  refresh();
  } catch (e) {
    $("issued").textContent = `签发失败（${e.message}）：成人档关闭时不能签发 adult/all`;
  }
};
$("logout-btn").onclick = () => { sessionStorage.removeItem("tvs-admin"); location.reload(); };

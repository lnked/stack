"use strict";
const byId = (id) => document.getElementById(id);
const project = byId("project"),
  statusFilter = byId("status"),
  search = byId("search");
let tasks = [],
  events = [],
  settings = [];
function element(tag, text) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  return node;
}
async function api(path, body) {
  const response = await fetch(
    path,
    body
      ? {
          method: "POST",
          headers: { "Content-Type": "application/json", "X-Stack-Request": "dashboard" },
          body: JSON.stringify({ ...body, agent: "dashboard" }),
        }
      : {},
  );
  const data = await response.json();
  if (!response.ok) throw new Error(data.error);
  return data;
}
async function refresh(path, body) {
  byId("error").textContent = "";
  try {
    if (path) await api(path, body);
    [tasks, events, settings] = await Promise.all(
      ["/tasks", "/history", "/settings"].map((p) => api(p)),
    );
    const projects = [
      ...new Set([...tasks, ...settings].map((t) => t.project).filter(Boolean)),
    ].sort();
    for (const [select, values] of [
      [project, projects],
      [statusFilter, ["queued", "running", "review", "reviewing", "done"]],
    ]) {
      const current = select.value;
      select.replaceChildren(select.options[0], ...values.map((v) => new Option(v, v)));
      if (values.includes(current)) select.value = current;
    }
    const cards = byId("projects");
    cards.replaceChildren();
    for (const name of projects) {
      const config = settings.find((s) => s.project === name);
      const group = tasks.filter((t) => t.project === name);
      const active = group.filter((t) => ["running", "reviewing"].includes(t.status)).length;
      const card = element("article"),
        label = element("div", name);
      label.append(
        element(
          "small",
          `${active} active · ${group.length} total${config?.paused ? " · Paused" : ""}`,
        ),
      );
      const button = element("button", config?.paused ? "Resume" : "Pause");
      button.onclick = () => refresh(config?.paused ? "/resume" : "/pause", { project: name });
      card.append(label, button);
      cards.append(card);
    }
    render();
  } catch (error) {
    byId("error").textContent = error.message;
  }
}
function priority(task) {
  if (task.status !== "queued") return String(task.priority);
  const form = element("form"),
    input = element("input");
  input.type = "number";
  input.required = true;
  input.setAttribute("aria-label", `Priority for task ${task.id}`);
  input.value = task.priority;
  form.append(input, element("button", "Save"));
  form.onsubmit = (event) => {
    event.preventDefault();
    if (!Number.isSafeInteger(input.valueAsNumber)) {
      byId("error").textContent = "Enter a safe integer priority.";
      return;
    }
    refresh(`/tasks/${task.id}/priority`, { priority: input.valueAsNumber });
  };
  return form;
}
function render() {
  const query = search.value.toLowerCase();
  const matches = (t) =>
    (!project.value || t.project === project.value) &&
    (!statusFilter.value || t.status === statusFilter.value) &&
    [t.title, t.agent, t.reviewer, t.id].some((v) =>
      String(v ?? "")
        .toLowerCase()
        .includes(query),
    );
  const visible = tasks.filter(matches);
  byId("count").textContent = `${visible.length} of ${tasks.length}`;
  function rows(id, values, n) {
    const body = byId(id);
    body.replaceChildren();
    for (const fields of values) {
      const row = body.insertRow();
      for (const field of fields) row.insertCell().append(field ?? "—");
    }
    if (!values.length) {
      const cell = body.insertRow().insertCell();
      cell.colSpan = n;
      cell.textContent = "No matching " + id + ".";
    }
  }
  rows(
    "tasks",
    visible.map((t) => [
      `#${t.id}  ${t.title}`,
      t.project,
      t.status + (t.expired ? " · expired" : ""),
      [t.agent, t.reviewer].filter(Boolean).join(" / ") || "—",
      priority(t),
    ]),
    5,
  );
  const titles = new Map(tasks.map((t) => [t.id, t.title]));
  rows(
    "events",
    events
      .filter((e) => matches({ ...e, title: titles.get(e.id) }))
      .reverse()
      .map((e) => [
        new Date(e.time * 1000).toLocaleString(),
        e.project,
        "#" + e.id,
        e.agent,
        e.action,
        e.status,
      ]),
    6,
  );
}
for (const field of [project, statusFilter, search]) field.oninput = render;
byId("refresh").onclick = () => refresh();
refresh();

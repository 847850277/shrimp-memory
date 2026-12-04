"use strict";

(() => {
  const byId = (id) => document.getElementById(id);
  const labels = {
    status: { active: "有效", deprecated: "已弃用", superseded: "已被替代", rejected: "已驳回", archived: "已归档" },
    verification: { verified_production: "线上已验证", verified_local: "本地已验证", deployed_unverified: "已部署待验证", implemented_local: "本地已实现", planned: "计划中", unknown: "未确认" },
    relation: { initial: "初版", version_update: "版本演进", parallel: "并列", conflict: "冲突" },
    environment: { local: "本地", staging: "预发", production: "生产", ci: "CI", general: "通用", unknown: "未知" },
    outcome: { success: "成功", failed: "失败", failure: "失败", partial: "部分完成" },
  };
  const state = {
    projects: [], project: "", topics: [], selected: new Map(), catalog: new Map(),
    expanded: new Map(), evidence: new Set(), editing: null, writing: false,
  };
  const token = byId("admin-token");
  const curateForm = byId("curate-form");
  const mergeForm = byId("merge-form");
  const numberFormat = new Intl.NumberFormat("zh-CN");
  const dateFormat = new Intl.DateTimeFormat("zh-CN", {
    year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false,
  });
  let projectRequest, treeRequest, runRequest, searchTimer, noticeTimer;
  let regionNumber = 0;

  function element(tag, className, text) {
    const item = document.createElement(tag);
    if (className) item.className = className;
    if (text !== undefined && text !== null) item.textContent = String(text);
    return item;
  }

  function button(text, action, className = "button") {
    const item = element("button", className, text);
    item.type = "button";
    item.addEventListener("click", action);
    return item;
  }

  function label(group, value) {
    return Object.hasOwn(labels[group], value) ? labels[group][value] : (value || "未记录");
  }

  function chip(text, tone) {
    return element("span", tone ? "chip " + tone : "chip", text);
  }

  function dateText(value) {
    if (!value) return "";
    const date = new Date(value);
    return Number.isNaN(date.valueOf()) ? value : dateFormat.format(date);
  }

  function shortId(id) {
    return id ? String(id).slice(0, 8) : "";
  }

  function notify(message, isError = false) {
    const notice = byId("notice");
    clearTimeout(noticeTimer);
    notice.textContent = message;
    notice.classList.toggle("error", isError);
    notice.hidden = false;
    noticeTimer = setTimeout(() => { notice.hidden = true; }, isError ? 8500 : 3500);
  }

  function messageBox(message, retry) {
    const box = element("div", "empty-state", message);
    if (retry) box.append(button("重试", retry));
    return box;
  }

  async function api(path, { signal, body } = {}) {
    const headers = { Accept: "application/json" };
    const options = { headers, credentials: "same-origin", redirect: "error", cache: "no-store", signal };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      if (token.value.trim()) headers["X-Admin-Token"] = token.value.trim();
      options.method = "POST";
      options.body = JSON.stringify(body);
    }
    let response;
    try {
      response = await fetch("/api/v1/" + path, options);
    } catch (error) {
      if (error.name === "AbortError") throw error;
      throw new Error("服务连接失败，请检查连接后重试。");
    }
    if (response.status === 401) throw new Error("管理口令缺失或不正确，请在页面顶部更新口令后重试。");
    const data = await response.json().catch(() => null);
    if (!response.ok) {
      const detail = data && (typeof data.error === "string" ? data.error : data.error?.message || data.message);
      throw new Error(detail || "请求失败（HTTP " + response.status + "）");
    }
    return data;
  }

  function updateStats() {
    const project = state.projects.find((item) => item.project === state.project);
    byId("active-project").textContent = state.project || "项目工作区";
    for (const [id, key] of [["topics", "topic_count"], ["active", "active_memory_count"], ["runs", "total_runs"], ["pending", "pending_runs"]]) {
      byId("metric-" + id).textContent = project?.[key] == null ? "—" : numberFormat.format(project[key]);
    }
  }

  function renderProjects() {
    const nav = byId("projects");
    nav.replaceChildren();
    byId("project-count").textContent = numberFormat.format(state.projects.length);
    for (const project of state.projects) {
      const item = button(project.project, () => selectProject(project.project), "project-link");
      if (project.project === state.project) item.setAttribute("aria-current", "true");
      nav.append(item);
    }
    if (!state.projects.length) nav.append(element("span", "sidebar-note", "暂无项目"));
    updateStats();
  }

  function clearSelection() {
    state.selected.clear();
    updateMergeButton();
  }

  function selectProject(project, load = true) {
    if (project === state.project) return;
    state.project = project;
    state.expanded.clear();
    state.evidence.clear();
    state.catalog.clear();
    state.topics = [];
    updateTopicOptions();
    clearSelection();
    renderProjects();
    if (load) loadTree();
  }

  async function loadWorkspace() {
    projectRequest?.abort();
    const controller = new AbortController();
    projectRequest = controller;
    const nav = byId("projects");
    nav.setAttribute("aria-busy", "true");
    try {
      const result = await api("projects", { signal: controller.signal });
      if (controller.signal.aborted) return;
      if (!Array.isArray(result?.projects)) throw new Error("项目列表响应格式有误");
      state.projects = result.projects;
      if (!state.projects.some((item) => item.project === state.project)) {
        selectProject(state.projects[0]?.project || "", false);
      }
      renderProjects();
      await loadTree();
    } catch (error) {
      if (controller.signal.aborted) return;
      nav.replaceChildren(messageBox(error.message, loadWorkspace));
      if (!state.project) {
        byId("tree").setAttribute("aria-busy", "false");
        byId("tree").replaceChildren(messageBox("暂时无法读取项目", loadWorkspace));
      }
    } finally {
      if (!controller.signal.aborted) nav.setAttribute("aria-busy", "false");
    }
  }

  async function loadTree() {
    clearTimeout(searchTimer);
    treeRequest?.abort();
    const controller = new AbortController();
    treeRequest = controller;
    const tree = byId("tree");
    tree.setAttribute("aria-busy", "true");
    byId("tree-count").textContent = "";
    if (!state.project) {
      tree.setAttribute("aria-busy", "false");
      tree.replaceChildren(messageBox("暂无项目，记录首条运行后可在这里查看。"));
      return;
    }
    tree.replaceChildren(messageBox("正在读取演进树…"));
    const params = new URLSearchParams({
      include_inactive: String(byId("include-inactive").checked),
      q: byId("search").value.trim(),
    });
    try {
      const result = await api("projects/" + encodeURIComponent(state.project) + "/tree?" + params, { signal: controller.signal });
      if (controller.signal.aborted) return;
      if (!Array.isArray(result?.topics)) throw new Error("演进树响应格式有误");
      state.topics = result.topics;
      for (const topic of state.topics) if (topic.topic_key) state.catalog.set(topic.topic_key, topic);
      updateTopicOptions();
      renderTree();
    } catch (error) {
      if (!controller.signal.aborted) tree.replaceChildren(messageBox(error.message, loadTree));
    } finally {
      if (!controller.signal.aborted) tree.setAttribute("aria-busy", "false");
    }
  }

  function updateTopicOptions() {
    const options = document.createDocumentFragment();
    for (const topic of state.catalog.values()) {
      const option = element("option");
      option.value = topic.topic_key;
      option.label = topic.title || topic.topic_key;
      options.append(option);
    }
    byId("topic-keys").replaceChildren(options);
  }

  function updateMergeButton() {
    const action = byId("merge-topics");
    action.disabled = state.selected.size === 0 || state.writing;
    action.textContent = state.selected.size ? "合并话题（" + state.selected.size + "）" : "合并话题";
    action.title = state.selected.size ? "选择目标话题并确认合并" : "先勾选要合并的话题";
  }

  function renderTree() {
    const tree = byId("tree");
    byId("tree-count").textContent = numberFormat.format(state.topics.length) + " 个话题";
    if (!state.topics.length) {
      const hint = byId("search").value.trim() ? "没有匹配的话题或记忆" : "当前视图暂无话题";
      const empty = messageBox(hint);
      if (byId("search").value.trim()) empty.append(button("清除搜索", () => { byId("search").value = ""; loadTree(); }));
      tree.replaceChildren(empty);
      return;
    }
    const cards = document.createDocumentFragment();
    state.topics.forEach((topic, index) => cards.append(topicCard(topic, index === 0)));
    tree.replaceChildren(cards);
  }

  function topicCard(topic, first) {
    const card = element("article", "topic");
    const head = element("div", "topic-head");
    const check = element("input", "topic-select");
    check.type = "checkbox";
    check.disabled = !topic.topic_key || topic.status === "archived";
    check.checked = state.selected.has(topic.topic_key);
    check.setAttribute("aria-label", "选择话题 " + (topic.title || topic.topic_key || ""));
    card.classList.toggle("is-selected", check.checked);
    check.addEventListener("change", () => {
      if (check.checked) state.selected.set(topic.topic_key, topic.title || topic.topic_key);
      else state.selected.delete(topic.topic_key);
      card.classList.toggle("is-selected", check.checked);
      updateMergeButton();
    });
    const heading = element("h3", "topic-title");
    const toggle = button("", () => setOpen(toggle.getAttribute("aria-expanded") !== "true"), "topic-toggle");
    const text = element("span", "topic-label");
    text.append(element("span", "topic-name", topic.title || topic.topic_key || "未归属话题"));
    if (topic.topic_key && topic.topic_key !== topic.title) text.append(element("span", "topic-key", topic.topic_key));
    toggle.append(text);
    if (topic.status && topic.status !== "active") toggle.append(chip(label("status", topic.status), "amber"));
    toggle.append(element("span", "topic-total", topic.series.length + " 个系列"), element("span", "chevron"));
    heading.append(toggle);
    head.append(check, heading);
    const body = element("div", "topic-body");
    body.id = "topic-content-" + (++regionNumber);
    toggle.setAttribute("aria-controls", body.id);
    let populated = false;
    const topicId = topic.id || topic.topic_key;
    function setOpen(open) {
      state.expanded.set(topicId, open);
      toggle.setAttribute("aria-expanded", String(open));
      card.classList.toggle("is-open", open);
      body.hidden = !open;
      if (!open || populated) return;
      populated = true;
      if (topic.description) body.append(element("p", "topic-description", topic.description));
      if (!topic.series.length) body.append(element("p", "hint", "该话题在当前视图中没有记忆。"));
      for (const series of topic.series) body.append(seriesBlock(series, topic));
    }
    setOpen(state.expanded.get(topicId) ?? first);
    card.append(head, body);
    return card;
  }

  function seriesBlock(series, topic) {
    const block = element("section", "series");
    const heading = element("div", "series-head");
    heading.append(element("h4", "", "知识系列"));
    const id = element("span", "series-id", shortId(series.knowledge_series_id));
    id.title = series.knowledge_series_id || "";
    heading.append(id);
    block.append(heading);
    const timeline = element("ol", "versions");
    const versions = [...series.versions].sort((a, b) => a.version_no - b.version_no || String(a.created_at).localeCompare(String(b.created_at)) || String(a.id).localeCompare(String(b.id)));
    for (const memory of versions) timeline.append(versionCard(memory, topic));
    block.append(timeline);
    return block;
  }

  function versionCard(memory, topic) {
    const row = element("li", "version");
    const version = element("span", "version-no", "v" + memory.version_no);
    const card = element("div", "version-card");
    card.append(element("p", "version-title", memory.title || "未命名记忆"));
    const chips = element("div", "chips");
    const relation = memory.relation_type;
    const verification = memory.verification_status || "unknown";
    const relationTone = relation === "conflict" ? "red" : relation === "parallel" ? "violet" : relation === "version_update" ? "blue" : "";
    const verificationTone = verification === "verified_production" ? "good" : verification === "verified_local" ? "blue" : verification === "deployed_unverified" ? "amber" : "";
    chips.append(chip(label("relation", relation), relationTone), chip(label("verification", verification), verificationTone));
    if (memory.environment) chips.append(chip(label("environment", memory.environment)));
    if (memory.status && memory.status !== "active") chips.append(chip(label("status", memory.status), "amber"));
    card.append(chips);
    if (memory.prompt) card.append(element("p", "version-content", memory.prompt));
    const meta = element("div", "version-meta");
    if (memory.created_at) meta.append(element("time", "", dateText(memory.created_at)));
    for (const [key, title] of [["previous_version_id", "前一版本"], ["related_memory_id", "关联记忆"], ["superseded_by", "替代记忆"]]) {
      if (memory[key]) {
        const link = element("span", "", title + " " + shortId(memory[key]));
        link.title = memory[key];
        meta.append(link);
      }
    }
    if (meta.childNodes.length) card.append(meta);
    if (memory.remark) card.append(element("p", "remark", "备注　" + memory.remark));
    const actions = element("div", "version-actions");
    actions.append(button("校准 / 移动话题", () => openCurate(memory, topic), "mini-button"));
    if (verification !== "verified_production") actions.append(button("标为线上已验证", () => quickCurate(memory.id, { verification_status: "verified_production" }), "mini-button"));
    const active = memory.status === "active";
    actions.append(button(active ? "弃用" : "恢复有效", () => quickCurate(memory.id, { status: active ? "deprecated" : "active" }), "mini-button"));
    card.append(actions, evidenceList(memory));
    row.append(version, card);
    return row;
  }

  function evidenceList(memory) {
    const details = element("details", "evidence");
    const sources = memory.sources || [];
    details.append(element("summary", "", "来源运行记录（" + sources.length + "）"));
    details.open = state.evidence.has(memory.id);
    let populated = false;
    function populate() {
      if (populated) return;
      populated = true;
      const list = element("div", "run-list");
      for (const source of sources) {
        const card = button("", () => openRun(source.id), "run-card");
        card.append(element("span", "run-title", source.summary || "查看原始运行"));
        const details = [shortId(source.id), source.source, source.outcome && label("outcome", source.outcome), dateText(source.created_at)];
        card.append(element("span", "run-meta", details.filter(Boolean).join(" · ")));
        list.append(card);
      }
      if (!sources.length) list.append(element("p", "hint", "暂无关联的来源记录"));
      details.append(list);
    }
    if (details.open) populate();
    details.addEventListener("toggle", () => {
      if (!details.isConnected) return;
      if (details.open) {
        state.evidence.add(memory.id);
        populate();
      } else state.evidence.delete(memory.id);
    });
    return details;
  }

  function runSection(title, value) {
    const section = element("section", "run-section");
    section.append(element("h3", "", title), element("pre", "conversation", value || "未记录"));
    return section;
  }

  async function openRun(id) {
    const dialog = byId("run-dialog");
    const content = byId("run-content");
    runRequest?.abort();
    const controller = new AbortController();
    runRequest = controller;
    content.replaceChildren(messageBox("正在读取来源记录…"));
    content.setAttribute("aria-busy", "true");
    if (!dialog.open) dialog.showModal();
    try {
      const result = await api("runs/" + encodeURIComponent(id), { signal: controller.signal });
      if (controller.signal.aborted) return;
      const run = result?.run;
      if (!run) throw new Error("运行详情响应格式有误");
      const facts = element("dl", "run-facts");
      for (const [name, value] of [["运行 ID", run.id], ["项目", run.project], ["来源", run.source], ["结果", run.outcome && label("outcome", run.outcome)], ["记录时间", dateText(run.created_at)]]) {
        if (value) facts.append(element("dt", "", name), element("dd", "", value));
      }
      content.replaceChildren(facts, runSection("运行摘要", run.response_summary), runSection("原始请求", run.request_text), runSection("完整响应", run.response_text));
      if (run.feedback) content.append(runSection("反馈", run.feedback));
      const tags = element("section", "run-section");
      tags.append(element("h3", "", "运行标签"));
      const list = element("div", "tag-list");
      for (const tag of result.tags || []) {
        const row = element("div", "tag-row");
        row.append(chip(tag.label || tag.tag_value || tag.tag_type, "blue"), element("span", "tag-key", [tag.tag_type, tag.tag_value].filter(Boolean).join(" / ")));
        if (tag.status) row.append(element("span", "hint", label("status", tag.status)));
        list.append(row);
      }
      if (!list.childNodes.length) list.append(element("p", "hint", "暂无标签"));
      tags.append(list);
      content.append(tags);
    } catch (error) {
      if (!controller.signal.aborted) content.replaceChildren(messageBox(error.message, () => openRun(id)));
    } finally {
      if (!controller.signal.aborted) content.setAttribute("aria-busy", "false");
    }
  }

  function formField(form, name) {
    return form.elements.namedItem(name);
  }

  function showFormError(id, message = "") {
    const box = byId(id);
    box.textContent = message;
    box.hidden = !message;
  }

  function showReplacementField() {
    byId("superseded-field").hidden = formField(curateForm, "status").value !== "superseded";
  }

  function openCurate(memory, topic) {
    if (state.writing) return;
    state.editing = { memory, topic };
    curateForm.reset();
    const values = {
      status: memory.status, verification_status: memory.verification_status || "unknown",
      environment: memory.environment, remark: memory.remark, superseded_by: memory.superseded_by,
      topic_key: topic.topic_key,
    };
    for (const [name, value] of Object.entries(values)) formField(curateForm, name).value = value || "";
    showReplacementField();
    byId("curate-context").textContent = (memory.title || "记忆") + " · v" + memory.version_no;
    showFormError("curate-error");
    byId("curate-dialog").showModal();
  }

  async function write(path, body, { dialog, errorId, message, afterSave } = {}) {
    if (state.writing) return;
    const project = state.project;
    state.writing = true;
    updateMergeButton();
    if (dialog) {
      dialog.setAttribute("aria-busy", "true");
      for (const action of dialog.querySelectorAll("button")) action.disabled = true;
    }
    if (errorId) showFormError(errorId);
    try {
      await api(path, { body });
      if (dialog?.open) dialog.close();
      if (state.project === project) afterSave?.();
      notify(message);
      await loadWorkspace();
    } catch (error) {
      if (errorId && dialog?.open) showFormError(errorId, error.message);
      else notify(error.message, true);
    } finally {
      if (dialog) {
        dialog.setAttribute("aria-busy", "false");
        for (const action of dialog.querySelectorAll("button")) action.disabled = false;
      }
      state.writing = false;
      updateMergeButton();
    }
  }

  function quickCurate(id, patch) {
    return write("memories/" + encodeURIComponent(id) + "/curate", patch, { message: "已更新记忆" });
  }

  function saveCurate(event) {
    event.preventDefault();
    if (!state.editing || state.writing) return;
    const { memory, topic } = state.editing;
    const values = new FormData(curateForm);
    const patch = {};
    for (const name of ["status", "verification_status", "environment", "remark"]) {
      const previous = memory[name] ?? (name === "verification_status" ? "unknown" : "");
      const value = values.get(name) ?? "";
      if (value !== previous) patch[name] = value;
    }
    const replacement = values.get("superseded_by").trim();
    if (values.get("status") === "superseded" && replacement && replacement !== memory.superseded_by) {
      patch.status = "superseded";
      patch.superseded_by = replacement;
    }
    const key = values.get("topic_key").trim();
    const title = values.get("topic_title").trim();
    if (key !== (topic.topic_key || "") || title) {
      if (!key) return showFormError("curate-error", "请输入或选择目标话题键");
      patch.topic_key = key;
      if (title) patch.topic_title = title;
    }
    if (!Object.keys(patch).length) {
      byId("curate-dialog").close();
      return;
    }
    write("memories/" + encodeURIComponent(memory.id) + "/curate", patch, {
      dialog: byId("curate-dialog"), errorId: "curate-error", message: "已保存校准",
    });
  }

  function openMerge() {
    if (!state.selected.size || state.writing) return;
    mergeForm.reset();
    byId("merge-context").textContent = state.project;
    const list = byId("merge-selected");
    list.replaceChildren();
    for (const [key, title] of state.selected) {
      const item = chip(title, "blue");
      item.title = key;
      list.append(item);
    }
    if (state.selected.size > 1) formField(mergeForm, "target_topic_key").value = state.selected.keys().next().value;
    showFormError("merge-error");
    byId("merge-dialog").showModal();
  }

  function saveMerge(event) {
    event.preventDefault();
    if (state.writing) return;
    const values = new FormData(mergeForm);
    const target = values.get("target_topic_key").trim();
    const sources = [...state.selected.keys()].filter((key) => key !== target);
    if (!target) return showFormError("merge-error", "请输入或选择目标话题键");
    if (!sources.length) return showFormError("merge-error", "请选择至少一个与目标不同的源话题");
    const payload = { project: state.project, source_topic_keys: sources, target_topic_key: target };
    for (const field of ["target_topic_title", "target_description", "reason"]) {
      const value = values.get(field).trim();
      if (value) payload[field] = value;
    }
    write("topics/merge", payload, {
      dialog: byId("merge-dialog"), errorId: "merge-error", message: "已合并话题",
      afterSave() { clearSelection(); state.catalog.clear(); },
    });
  }

  // Restricted browser storage may be unavailable; the in-page input still works.
  try { token.value = sessionStorage.getItem("shrimp-memory.admin-token") || ""; } catch {}
  token.addEventListener("input", () => {
    try {
      const key = "shrimp-memory.admin-token";
      if (token.value) sessionStorage.setItem(key, token.value);
      else sessionStorage.removeItem(key);
    } catch {}
  });

  byId("refresh").addEventListener("click", loadWorkspace);
  byId("search").addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(loadTree, 220);
  });
  byId("include-inactive").addEventListener("change", loadTree);
  byId("merge-topics").addEventListener("click", openMerge);
  mergeForm.addEventListener("submit", saveMerge);
  curateForm.addEventListener("submit", saveCurate);
  formField(curateForm, "status").addEventListener("change", showReplacementField);
  byId("run-dialog").addEventListener("close", () => runRequest?.abort());
  for (const close of document.querySelectorAll("[data-close]")) {
    close.addEventListener("click", () => close.closest("dialog").close());
  }
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.addEventListener("cancel", (event) => {
      if (dialog.getAttribute("aria-busy") === "true") event.preventDefault();
    });
  }
  loadWorkspace();
})();

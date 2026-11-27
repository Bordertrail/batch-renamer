const byId = (id) => document.getElementById(id);
const post = (action, data = {}) => window.ipc.postMessage(JSON.stringify({ action, ...data }));
const applyButton = byId("apply");
const confirmation = byId("confirm");
const numericIds = ["start", "step", "width"];
const controls = ["add-files", "add-folders", "clear-sources", "refresh"];
let sources = [];
let preview;
let requestId = 0;
let timer;
let busy = false;
let completed = false;

function rules() {
  const number = (id) => {
    const field = byId(id);
    return field.validity.valid && Number.isSafeInteger(field.valueAsNumber) ? field.valueAsNumber : null;
  };
  return {
    prefix: byId("prefix").value,
    suffix: byId("suffix").value,
    start: number("start"),
    step: number("step"),
    width: number("width"),
    keep_extension: byId("keep-extension").checked,
    recursive: byId("recursive").checked,
    include_hidden: byId("include-hidden").checked,
    descending: byId("order").value === "desc",
    mode: document.querySelector('input[name="mode"]:checked').value,
    output_name: byId("output-name").value,
  };
}

function renderExample(settings) {
  const { start, step, width, prefix, suffix, keep_extension } = settings;
  const valid = start !== null && step !== null && width !== null && Number.isSafeInteger(start + 2 * step);
  const example = valid ? [0, 1, 2].map((index) =>
    prefix + String(start + index * step).padStart(width, "0") + suffix + (keep_extension ? ".pdf" : "")
  ).join("、") : "请填写有效的序号设置";
  byId("example").textContent = example;
  byId("example").title = example;
}

function status(title, detail, icon = "") {
  byId("status-title").textContent = title;
  byId("status-detail").textContent = detail;
  byId("status-detail").title = detail;
  byId("status-icon").className = "status-icon " + icon;
}

function alertText(message) {
  byId("alert").textContent = message;
  byId("alert").hidden = !message;
}

function renderEmpty(title, detail) {
  byId("rows").replaceChildren();
  byId("preview-count").hidden = true;
  byId("preview-bottom").hidden = true;
  byId("empty").hidden = false;
  byId("empty-title").textContent = title;
  byId("empty-description").textContent = detail;
}

function schedulePreview(delay = 220) {
  if (busy) return;
  completed = false;
  const id = ++requestId;
  clearTimeout(timer);
  preview = undefined;
  applyButton.disabled = true;
  byId("reveal").hidden = true;
  byId("refresh").hidden = !sources.length;
  alertText("");
  const settings = rules();
  renderExample(settings);
  const copying = settings.mode === "copy";
  byId("copy-options").hidden = !copying;
  byId("in-place-note").hidden = copying;

  const invalid = numericIds.filter((field) => settings[field] === null);
  for (const field of numericIds) byId(field).setAttribute("aria-invalid", invalid.includes(field));

  if (!sources.length) {
    renderEmpty("还没有可预览的文件", "添加来源后，这里会显示改名前后的文件名。");
    status("等待添加文件", "选择来源后会自动生成预览。");
  } else if (invalid.length) {
    renderEmpty("请检查序号设置", "起始序号为非负整数，步长至少为 1，补零位数为 1 到 20。");
    status("请检查命名规则", "修正设置后会自动更新预览。", "error");
  } else {
    renderEmpty("正在生成预览", "正在读取来源文件并检查目标名称。");
    status("正在预览", "处理前请核对新旧文件名。", "busy");
    timer = setTimeout(() => post("preview", { id, rules: settings }), delay);
  }
}

function element(tag, value, className) {
  const node = document.createElement(tag);
  if (value !== null) node.textContent = value;
  if (className) node.className = className;
  return node;
}

function renderSources(items) {
  sources = items;
  const list = document.createDocumentFragment();
  items.forEach((item, index) => {
    const li = element("li", null);
    const name = element("span", item.name, "source-name");
    li.title = item.path;
    const kind = element("span", item.folder ? "文件夹" : "文件", "source-type");
    const button = element("button", "×", "remove-source");
    button.type = "button";
    button.disabled = busy;
    button.setAttribute("aria-label", "移除 " + item.name);
    button.addEventListener("click", () => post("remove", { index }));
    li.append(name, kind, button);
    list.append(li);
  });
  byId("source-list").replaceChildren(list);
  byId("source-list").hidden = !items.length;
  byId("clear-sources").hidden = !items.length;
}

function fileCell(name, parent) {
  const cell = element("td", null);
  cell.title = parent + "/" + name;
  cell.append(element("span", name, "file-name"), element("small", parent));
  return cell;
}

function renderPreview(data) {
  preview = data;
  if (data.count === 0) {
    renderEmpty("没有找到可处理的文件", data.skipped
      ? `已跳过 ${data.skipped} 个隐藏、链接或其他特殊项目。`
      : "可尝试添加文件，或勾选「包含子文件夹」。");
    status("没有可处理的文件", "请调整来源或命名规则。");
    return;
  }
  byId("empty").hidden = true;
  byId("preview-count").hidden = false;
  byId("preview-count").textContent = `${data.count} 个文件`;
  byId("rows").replaceChildren(...data.rows.map((row) => {
    const tr = element("tr", null, row.unchanged ? "unchanged" : "");
    const operation = element("td", row.unchanged ? "＝" : "→");
    operation.setAttribute("aria-label", row.unchanged ? "名称保持不变" : "改为");
    tr.append(fileCell(row.source, row.source_parent), operation, fileCell(row.target, row.target_parent));
    return tr;
  }));
  byId("table-scroll").scrollTop = 0;
  const pages = Math.ceil(data.count / data.page_size);
  const notes = [];
  if (data.skipped) notes.push(`已跳过 ${data.skipped} 个隐藏、链接或其他特殊项目`);
  if (!data.output && data.changes < data.count) notes.push(`${data.count - data.changes} 个名称保持不变`);
  byId("preview-detail").textContent = notes.join(" · ");
  byId("preview-bottom").hidden = pages < 2 && notes.length === 0;
  byId("pages").hidden = pages < 2;
  byId("page-number").textContent = `${data.page + 1} / ${pages}`;
  byId("previous").disabled = busy || data.page === 0;
  byId("next").disabled = busy || data.page + 1 >= pages;
  if (completed) return;

  const count = data.output ? data.count : data.changes;
  applyButton.disabled = busy || count === 0;
  status(count ? `将处理 ${count} 个文件` : "文件名已符合规则", data.output
    ? data.output
    : "原地改名，名称在当前目录内更新。", count ? "active" : "");
}

function setBusy(value) {
  busy = value;
  byId("rule-fields").disabled = value;
  byId("output-fields").disabled = value;
  for (const id of controls) byId(id).disabled = value;
  document.querySelectorAll(".remove-source").forEach((button) => { button.disabled = value; });
  if (preview) {
    byId("previous").disabled = value || preview.page === 0;
    byId("next").disabled = value || (preview.page + 1) * preview.page_size >= preview.count;
  }
  applyButton.disabled = true;
  applyButton.firstChild.textContent = value ? "正在处理 " : "开始重命名 ";
}

window.receiveFromApp = (message) => {
  switch (message.type) {
    case "state":
      renderSources(message.items);
      byId("destination").textContent = message.destination || "来源所在位置";
      byId("destination").title = message.destination || "";
      byId("reset-destination").hidden = !message.customDestination;
      if (confirmation.open) confirmation.close("cancel");
      schedulePreview(0);
      break;
    case "drag":
      byId("dropzone").classList.toggle("active", message.active && !busy && !confirmation.open);
      break;
    case "preview":
      if (message.id === requestId) renderPreview(message.data);
      break;
    case "preview_error":
      if (message.id === requestId) {
        renderEmpty("暂时无法生成预览", "请根据下方提示调整设置，再重新预览。");
        alertText(message.message);
        status("预览遇到问题", "处理尚未开始。", "error");
      }
      break;
    case "applied":
      setBusy(false);
      completed = true;
      byId("reveal").hidden = !message.output;
      status(`已处理 ${message.count} 个文件`, message.output || "已在原位置完成改名。", "active");
      break;
    case "apply_error":
      setBusy(false);
      preview = undefined;
      renderEmpty("处理未完成", "请查看错误详情，再重新预览。");
      alertText(message.message);
      status("处理未完成", "查看下方详情，重新预览后可再次处理。", "error");
      break;
    case "notice":
      alertText(message.message);
      break;
  }
};

byId("rule-fields").addEventListener("input", () => schedulePreview());
byId("output-fields").addEventListener("input", () => schedulePreview());
byId("refresh").addEventListener("click", () => schedulePreview(0));
for (const [id, action] of [
  ["add-files", "pick_files"],
  ["add-folders", "pick_folders"],
  ["clear-sources", "clear"],
  ["choose-destination", "pick_destination"],
  ["reset-destination", "reset_destination"],
  ["reveal", "reveal"],
]) {
  byId(id).addEventListener("click", () => post(action));
}
for (const [id, offset] of [["previous", -1], ["next", 1]]) {
  byId(id).addEventListener("click", () => {
    if (preview) post("show_page", { id: requestId, page: preview.page + offset });
  });
}

applyButton.addEventListener("click", () => {
  if (!preview || busy || completed) return;
  const count = preview.output ? preview.count : preview.changes;
  byId("confirm-title").textContent = preview.output ? "确认另存副本" : "确认原地改名";
  byId("confirm-detail").textContent = preview.output
    ? `将 ${count} 个文件按预览名称复制到以下位置，保留来源文件和目录层级。\n\n${preview.output}`
    : `将直接修改 ${count} 个文件的名称。请核对预览中的新旧文件名。`;
  confirmation.returnValue = "";
  confirmation.showModal();
});

confirmation.addEventListener("close", () => {
  if (confirmation.returnValue !== "apply" || !preview) return;
  setBusy(true);
  status("正在处理文件", "请等待批量操作完成。", "busy");
  post("apply", { id: requestId });
});

post("ready");

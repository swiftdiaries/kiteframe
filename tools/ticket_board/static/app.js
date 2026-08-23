"use strict";

const LABELS = ["ready-for-agent", "needs-triage", "needs-info", "ready-for-human", "wontfix"];
const state = { feature: null, activeLabels: new Set(LABELS), selectedTicket: null };

const byId = (id) => document.getElementById(id);
const element = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
};

function ticketByNumber(number) {
  return state.feature.tickets.find((ticket) => ticket.number === number);
}

function percentage(ticket) {
  const checked = ticket.acceptanceCriteria.filter((criterion) => criterion.checked).length;
  return Math.round((checked / ticket.acceptanceCriteria.length) * 100);
}

function chip(label) {
  return element("span", `chip chip-${label}`, label);
}

function ticketCard(ticket, frontier = false) {
  const card = element("button", `ticket-card${frontier ? " frontier-card" : ""}`);
  card.type = "button";
  card.setAttribute("aria-label", `Open ticket ${ticket.number}: ${ticket.title}`);
  card.addEventListener("click", () => openTicket(ticket.number));

  const top = element("div", "card-top");
  top.append(element("span", "ticket-number", String(ticket.number).padStart(2, "0")), chip(ticket.triage));
  card.append(top, element("h3", "", ticket.title));

  const blockers = ticket.blockedBy.length
    ? `Blocked by ${ticket.blockedBy.map((number) => String(number).padStart(2, "0")).join(", ")}`
    : "No blockers";
  card.append(element("p", "", blockers));

  const bottom = element("div", "card-bottom");
  bottom.append(element("span", "state-label", ticket.state));
  const track = element("span", "progress-track");
  const fill = element("span");
  fill.style.width = `${percentage(ticket)}%`;
  track.append(fill);
  track.setAttribute("aria-label", `${percentage(ticket)} percent of acceptance criteria complete`);
  bottom.append(track);
  card.append(bottom);
  return card;
}

function renderTelemetry() {
  const tickets = state.feature.tickets;
  const resolved = tickets.filter((ticket) => ticket.state === "resolved").length;
  const allCriteria = tickets.flatMap((ticket) => ticket.acceptanceCriteria);
  const checked = allCriteria.filter((criterion) => criterion.checked).length;
  byId("frontier-count").textContent = String(state.feature.frontier.length);
  byId("resolved-count").textContent = `${resolved}/${tickets.length}`;
  byId("progress-count").textContent = `${Math.round((checked / allCriteria.length) * 100)}%`;
}

function renderFrontier() {
  const list = byId("frontier-list");
  list.replaceChildren();
  if (!state.feature.frontier.length) {
    list.append(element("p", "frontier-empty", "No ticket is ready. Resolve blockers or update triage status to open the next lane."));
    return;
  }
  for (const number of state.feature.frontier) list.append(ticketCard(ticketByNumber(number), true));
}

function defaultLanes() {
  return [{ id: "all", title: "All tickets", description: "Dependency-ordered execution", ticketNumbers: state.feature.tickets.map((ticket) => ticket.number) }];
}

function renderLanes() {
  const container = byId("ticket-lanes");
  container.replaceChildren();
  for (const lane of state.feature.lanes || defaultLanes()) {
    const visible = lane.ticketNumbers
      .map(ticketByNumber)
      .filter((ticket) => ticket && state.activeLabels.has(ticket.triage));
    if (!visible.length) continue;
    const section = element("section", `lane lane-${lane.id}`);
    section.setAttribute("aria-labelledby", `lane-${lane.id}-title`);
    const heading = element("header", "lane-heading");
    const title = element("h2", "", lane.title);
    title.id = `lane-${lane.id}-title`;
    heading.append(title, element("p", "", lane.description));
    const tickets = element("div", "lane-tickets");
    for (const ticket of visible) tickets.append(ticketCard(ticket));
    section.append(heading, tickets);
    container.append(section);
  }
}

function renderFilters() {
  const container = byId("triage-filters");
  container.replaceChildren();
  for (const label of LABELS) {
    const button = element("button", "filter-button", label);
    button.type = "button";
    button.setAttribute("aria-pressed", String(state.activeLabels.has(label)));
    button.addEventListener("click", () => {
      if (state.activeLabels.has(label)) state.activeLabels.delete(label);
      else state.activeLabels.add(label);
      renderFilters();
      renderLanes();
    });
    container.append(button);
  }
}

function selectField(labelText, current, options, onChange) {
  const field = element("div", "field");
  const label = element("label", "", labelText);
  const select = document.createElement("select");
  label.htmlFor = `field-${labelText.toLowerCase().replaceAll(" ", "-")}`;
  select.id = label.htmlFor;
  for (const value of options) {
    const option = element("option", "", value);
    option.value = value;
    option.selected = value === current;
    select.append(option);
  }
  select.addEventListener("change", () => onChange(select.value));
  field.append(label, select);
  return field;
}

function activityItem(item, kind) {
  const node = element("li", "activity-item");
  const meta = kind === "comment" ? `${item.author} · ${item.createdAt}` : `${item.kind} · ${item.ref} · ${item.createdAt}`;
  node.append(element("p", "activity-meta", meta), element("p", "", kind === "comment" ? item.body : item.note));
  return node;
}

function detailSection(title) {
  const section = element("section", "detail-section");
  section.append(element("h3", "", title));
  return section;
}

function renderDialog(ticket) {
  byId("dialog-kicker").textContent = `Ticket ${String(ticket.number).padStart(2, "0")} · ${ticket.state}`;
  byId("dialog-title").textContent = ticket.title;
  const content = byId("dialog-content");
  content.replaceChildren();
  content.append(element("p", "ticket-delivery", ticket.whatToBuild));

  const blockers = detailSection("Blocking edges");
  const blockerList = element("div", "blockers");
  if (ticket.blockedBy.length) {
    for (const number of ticket.blockedBy) blockerList.append(element("span", "blocker", `Ticket ${String(number).padStart(2, "0")}`));
  } else blockerList.append(element("span", "blocker", "None — can start immediately"));
  blockers.append(blockerList);
  content.append(blockers);

  const controls = element("div", "detail-grid");
  const lifecycleOptions = ticket.state === "resolved"
    ? ["resolved"]
    : ticket.state === "claimed"
      ? ["claimed", "open", "resolved"]
      : state.feature.frontier.includes(ticket.number)
        ? ["open", "claimed"]
        : ["open"];
  controls.append(
    selectField("Lifecycle", ticket.state, lifecycleOptions, (value) => patchTicket(ticket.number, { state: value }, "Lifecycle updated")),
    selectField("Triage", ticket.triage, LABELS, (value) => patchTicket(ticket.number, { triage: value }, "Triage updated")),
  );
  content.append(controls);

  const acceptance = detailSection("Acceptance criteria");
  const criteria = element("ul", "criteria-list");
  for (const criterion of ticket.acceptanceCriteria) {
    const item = element("li", "criterion");
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.checked = criterion.checked;
    checkbox.setAttribute("aria-label", criterion.text);
    checkbox.addEventListener("change", () => patchTicket(ticket.number, { acceptance: { [criterion.id]: checkbox.checked } }, "Acceptance updated"));
    item.append(checkbox, element("span", "", criterion.text));
    criteria.append(item);
  }
  acceptance.append(criteria);
  content.append(acceptance);

  content.append(activitySection(ticket, "Comments", "comment"), activitySection(ticket, "Evidence", "evidence"));
}

function activitySection(ticket, title, kind) {
  const section = detailSection(title);
  const list = element("ul", "activity-list");
  const values = kind === "comment" ? ticket.comments : ticket.evidence;
  for (const item of values) list.append(activityItem(item, kind));
  if (!values.length) list.append(element("li", "activity-item", `No ${title.toLowerCase()} yet.`));
  section.append(list);

  const form = element("form", "field");
  if (kind === "comment") {
    const row = element("div", "form-row");
    const author = document.createElement("input");
    author.required = true;
    author.placeholder = "Author";
    author.setAttribute("aria-label", "Comment author");
    const body = document.createElement("textarea");
    body.required = true;
    body.placeholder = "Add execution context or a review note";
    body.setAttribute("aria-label", "Comment body");
    row.append(author, body);
    form.append(row, submitButton("Add comment"));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      patchTicket(ticket.number, { comment: { author: author.value, body: body.value } }, "Comment added");
    });
  } else {
    const row = element("div", "form-row");
    const kindInput = document.createElement("input");
    kindInput.required = true;
    kindInput.placeholder = "Kind (test, commit, review)";
    kindInput.setAttribute("aria-label", "Evidence kind");
    const ref = document.createElement("input");
    ref.required = true;
    ref.placeholder = "Reference";
    ref.setAttribute("aria-label", "Evidence reference");
    const note = document.createElement("textarea");
    note.required = true;
    note.placeholder = "What this evidence proves";
    note.setAttribute("aria-label", "Evidence note");
    row.append(kindInput, ref);
    form.append(row, note, submitButton("Add evidence"));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      patchTicket(ticket.number, { evidence: { kind: kindInput.value, ref: ref.value, note: note.value } }, "Evidence added");
    });
  }
  section.append(form);
  return section;
}

function submitButton(text) {
  const button = element("button", "primary-button", text);
  button.type = "submit";
  return button;
}

function openTicket(number) {
  state.selectedTicket = number;
  renderDialog(ticketByNumber(number));
  byId("ticket-dialog").showModal();
}

async function patchTicket(number, update, successMessage) {
  try {
    const response = await fetch(`/api/tickets/${number}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(update),
    });
    const payload = await response.json();
    if (!response.ok) throw new Error(payload.error || "Ticket update failed");
    state.feature = payload;
    render();
    renderDialog(ticketByNumber(number));
    showToast(successMessage);
  } catch (error) {
    showToast(error.message);
  }
}

function showToast(message) {
  const toast = byId("toast");
  toast.textContent = message;
  toast.classList.add("visible");
  window.setTimeout(() => toast.classList.remove("visible"), 2600);
}

function render() {
  document.title = `${state.feature.title} · execution board`;
  byId("feature-title").textContent = state.feature.title;
  byId("feature-summary").textContent = state.feature.summary;
  renderTelemetry();
  renderFrontier();
  renderFilters();
  renderLanes();
}

async function start() {
  try {
    const response = await fetch("/api/feature");
    const payload = await response.json();
    if (!response.ok) throw new Error(payload.error || "Ticket graph could not be loaded");
    state.feature = payload;
    render();
  } catch (error) {
    const banner = element("p", "error-banner", `Board unavailable: ${error.message}`);
    byId("ticket-lanes").replaceChildren(banner);
    byId("feature-summary").textContent = "Fix the ticket data, then reload this page.";
  }
}

byId("dialog-close").addEventListener("click", () => byId("ticket-dialog").close());
byId("ticket-dialog").addEventListener("click", (event) => {
  if (event.target === byId("ticket-dialog")) byId("ticket-dialog").close();
});
start();

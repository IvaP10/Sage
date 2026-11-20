const permission = { permissions: ["downloads"] };
const button = document.getElementById("permission");
const status = document.getElementById("status");
let allowed = false;

async function refresh() {
  try {
    allowed = await chrome.permissions.contains(permission);
    button.textContent = allowed ? "Remove access" : "Allow access";
    button.disabled = false;
  } catch {
    status.textContent = "Could not check download access.";
  }
}

button.addEventListener("click", async () => {
  button.disabled = true;
  status.textContent = "";
  try {
    if (allowed) await chrome.permissions.remove(permission);
    else if (!await chrome.permissions.request(permission)) status.textContent = "Download access is off.";
  } catch {
    status.textContent = "Could not change download access.";
  }
  await refresh();
});

refresh();

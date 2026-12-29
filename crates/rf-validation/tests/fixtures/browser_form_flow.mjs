const result = document.querySelector("#result");

function nextLoad(frame) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(Error("Form navigation did not finish")), 5000);
    frame.addEventListener("load", () => { clearTimeout(timer); resolve(); }, { once: true });
  });
}

try {
  const frame = document.createElement("iframe");
  frame.src = "/signup";
  const loaded = nextLoad(frame);
  document.body.append(frame);
  await loaded;
  const failed = nextLoad(frame);
  frame.contentDocument.querySelector("#email").value = "invalid-email";
  frame.contentDocument.querySelector("#password").value = "discard-this-secret";
  frame.contentDocument.querySelector("form").requestSubmit();
  await failed;
  if (frame.contentWindow.location.pathname !== "/signup"
      || frame.contentDocument.querySelector("#email").value !== "invalid-email"
      || !frame.contentDocument.querySelector("#email-error").textContent
      || frame.contentDocument.querySelector("#password").value
      || frame.contentDocument.documentElement.innerHTML.includes("discard-this-secret")) {
    throw Error("The redirected form did not isolate validation feedback");
  }
  const refreshed = nextLoad(frame);
  frame.contentWindow.location.reload();
  await refreshed;
  if (frame.contentDocument.querySelector("#email").value
      || frame.contentDocument.querySelector("#email-error").textContent) {
    throw Error("The browser form flash survived an extra request");
  }
  result.textContent = "passed";
} catch (error) {
  result.textContent = "failed: " + error.message;
}

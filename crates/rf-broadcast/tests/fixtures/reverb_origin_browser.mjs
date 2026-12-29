const result = document.querySelector("#result");

function handshake(key) {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(`ws://${location.host}/app/${key}?protocol=7`);
    const timeout = setTimeout(() => {
      socket.close();
      reject(Error("WebSocket handshake did not finish"));
    }, 4000);
    let opened = false;
    socket.addEventListener("open", () => { opened = true; });
    socket.addEventListener("message", (event) => {
      clearTimeout(timeout);
      try {
        const message = JSON.parse(event.data);
        resolve({ opened, established: message.event === "pusher:connection_established" && !!JSON.parse(message.data).socket_id });
      } catch (error) {
        reject(error);
      }
      socket.close();
    }, { once: true });
    socket.addEventListener("close", () => {
      clearTimeout(timeout);
      resolve({ opened, established: false });
    }, { once: true });
  });
}

try {
  const valid = await handshake("allowed");
  const denied = await handshake("blocked");
  if (!valid.opened || !valid.established || denied.opened) {
    throw Error("The browser origin policy did not select the expected application");
  }
  result.textContent = "passed";
} catch (error) {
  result.textContent = "failed: " + error.message;
}

// A stand-in Esplora for the mine's epoch clock: answers
// GET /api/blocks/tip/height with a fixed height (CHAIN_TIP_HEIGHT), so
// epochs are on without a network. POST /height {"height": n} moves it.
import { createServer } from "node:http";

let height = Number(process.env.CHAIN_TIP_HEIGHT ?? 927000);
const port = Number(process.env.CHAIN_TIP_PORT ?? 3350);

createServer((req, res) => {
  if (req.method === "GET" && req.url.endsWith("/blocks/tip/height")) {
    res.end(String(height));
  } else if (req.method === "POST" && req.url === "/height") {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      height = Number(JSON.parse(body).height);
      res.end(String(height));
    });
  } else {
    res.statusCode = 404;
    res.end();
  }
}).listen(port, "127.0.0.1", () => console.log(`chain tip ${height} on :${port}`));

const http = require("node:http");
const greeting = require("greeting");

http.createServer((request, response) => {
  response.end(greeting());
}).listen(8080, "0.0.0.0");

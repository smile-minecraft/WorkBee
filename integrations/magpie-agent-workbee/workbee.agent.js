// workbee.agent.js - Magpie agent descriptor for WorkBee (zero dependencies).
// Magpie owns the TOML write: these dot paths are applied in place to
// ~/.config/workbee/config.toml and restored byte-for-byte on disconnect.
export const agent = {
  id: "workbee",
  name: "WorkBee",
  bin: "workbee",
  dir: "~/.config/workbee",
  config: "~/.config/workbee/config.toml",
  format: "toml",
  model: "llm.model",
  ua: ["workbee"],
  wsl: true,
  icon: "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjE3MiAxNzMgNjgwIDY4MCIgcm9sZT0iaW1nIiBhcmlhLWxhYmVsPSJXb3JrQmVlIj4KICA8dGl0bGU+V29ya0JlZTwvdGl0bGU+CiAgPGRlZnM+PGNsaXBQYXRoIGlkPSJ3Yi1ib2R5Ij48cGF0aCBkPSJNNzU0LjAgNTUyLjBDNzU0LjAgNTY0LjMgNzUzLjMgNTc3LjcgNzUyLjAgNTg5LjBDNzUwLjYgNjAwLjMgNzQ4LjYgNjEwLjEgNzQ1LjkgNjIwLjBDNzQzLjIgNjI5LjggNzM5LjggNjM5LjIgNzM1LjggNjQ4LjJDNzMxLjggNjU3LjIgNzI3LjEgNjY1LjkgNzIxLjggNjc0LjBDNzE2LjYgNjgyLjIgNzEwLjYgNjkwLjAgNzA0LjIgNjk3LjRDNjk3LjcgNzA0LjcgNjkwLjYgNzExLjYgNjgyLjkgNzE4LjFDNjc1LjMgNzI0LjUgNjY3LjEgNzMwLjUgNjU4LjQgNzM2LjBDNjQ5LjcgNzQxLjQgNjQwLjQgNzQ2LjQgNjMwLjcgNzUwLjlDNjIxLjAgNzU1LjMgNjEwLjggNzU5LjMgNjAwLjEgNzYyLjZDNTg5LjQgNzY2LjAgNTc4LjMgNzY4LjkgNTY2LjYgNzcxLjFDNTU0LjkgNzczLjQgNTQzLjMgNzc1LjEgNTI5LjkgNzc2LjNDNTE2LjQgNzc3LjQgNTAwLjYgNzc4LjAgNDg2LjAgNzc4LjBDNDcxLjQgNzc4LjAgNDU1LjYgNzc3LjQgNDQyLjEgNzc2LjNDNDI4LjcgNzc1LjEgNDE3LjEgNzczLjQgNDA1LjQgNzcxLjFDMzkzLjcgNzY4LjkgMzgyLjYgNzY2LjAgMzcxLjkgNzYyLjZDMzYxLjIgNzU5LjMgMzUxLjAgNzU1LjMgMzQxLjMgNzUwLjlDMzMxLjYgNzQ2LjQgMzIyLjMgNzQxLjQgMzEzLjYgNzM2LjBDMzA0LjkgNzMwLjUgMjk2LjcgNzI0LjUgMjg5LjEgNzE4LjFDMjgxLjQgNzExLjYgMjc0LjMgNzA0LjcgMjY3LjggNjk3LjRDMjYxLjQgNjkwLjAgMjU1LjQgNjgyLjIgMjUwLjIgNjc0LjBDMjQ0LjkgNjY1LjkgMjQwLjIgNjU3LjIgMjM2LjIgNjQ4LjJDMjMyLjIgNjM5LjIgMjI4LjggNjI5LjggMjI2LjEgNjIwLjBDMjIzLjQgNjEwLjEgMjIxLjQgNjAwLjMgMjIwLjAgNTg5LjBDMjE4LjcgNTc3LjcgMjE4LjAgNTY0LjMgMjE4LjAgNTUyLjBDMjE4LjAgNTM5LjcgMjE4LjcgNTI2LjMgMjIwLjAgNTE1LjBDMjIxLjQgNTAzLjcgMjIzLjQgNDkzLjkgMjI2LjEgNDg0LjBDMjI4LjggNDc0LjIgMjMyLjIgNDY0LjggMjM2LjIgNDU1LjhDMjQwLjIgNDQ2LjggMjQ0LjkgNDM4LjEgMjUwLjIgNDMwLjBDMjU1LjQgNDIxLjggMjYxLjQgNDE0LjAgMjY3LjggNDA2LjZDMjc0LjMgMzk5LjMgMjgxLjQgMzkyLjQgMjg5LjEgMzg1LjlDMjk2LjcgMzc5LjUgMzA0LjkgMzczLjUgMzEzLjYgMzY4LjBDMzIyLjMgMzYyLjYgMzMxLjYgMzU3LjYgMzQxLjMgMzUzLjFDMzUxLjAgMzQ4LjcgMzYxLjIgMzQ0LjcgMzcxLjkgMzQxLjRDMzgyLjYgMzM4LjAgMzkzLjcgMzM1LjEgNDA1LjQgMzMyLjlDNDE3LjEgMzMwLjYgNDI4LjcgMzI4LjkgNDQyLjEgMzI3LjdDNDU1LjYgMzI2LjYgNDcxLjQgMzI2LjAgNDg2LjAgMzI2LjBDNTAwLjYgMzI2LjAgNTE2LjQgMzI2LjYgNTI5LjkgMzI3LjdDNTQzLjMgMzI4LjkgNTU0LjkgMzMwLjYgNTY2LjYgMzMyLjlDNTc4LjMgMzM1LjEgNTg5LjQgMzM4LjAgNjAwLjEgMzQxLjRDNjEwLjggMzQ0LjcgNjIxLjAgMzQ4LjcgNjMwLjcgMzUzLjFDNjQwLjQgMzU3LjYgNjQ5LjcgMzYyLjYgNjU4LjQgMzY4LjBDNjY3LjEgMzczLjUgNjc1LjMgMzc5LjUgNjgyLjkgMzg1LjlDNjkwLjYgMzkyLjQgNjk3LjcgMzk5LjMgNzA0LjIgNDA2LjZDNzEwLjYgNDE0LjAgNzE2LjYgNDIxLjggNzIxLjggNDMwLjBDNzI3LjEgNDM4LjEgNzMxLjggNDQ2LjggNzM1LjggNDU1LjhDNzM5LjggNDY0LjggNzQzLjIgNDc0LjIgNzQ1LjkgNDg0LjBDNzQ4LjYgNDkzLjkgNzUwLjYgNTAzLjcgNzUyLjAgNTE1LjBDNzUzLjMgNTI2LjMgNzU0LjAgNTM5LjcgNzU0LjAgNTUyLjBaIi8+PC9jbGlwUGF0aD48L2RlZnM+CiAgPGcgc3Ryb2tlPSIjM0UzNzJGIiBzdHJva2Utd2lkdGg9IjE0IiBzdHJva2UtbGluZWpvaW49InJvdW5kIj4KICAgIDxlbGxpcHNlIGN4PSI1MTkiIGN5PSIyODIiIHJ4PSI2NyIgcnk9IjUxLjUiIHRyYW5zZm9ybT0icm90YXRlKDUyIDUxOSAyODIpIiBmaWxsPSIjQjVENUUwIi8+CiAgICA8cGF0aCBkPSJNNjkwLjIgMjU4LjBDNjkxLjQgMjYxLjEgNjkyLjQgMjY0LjQgNjkzLjAgMjY3LjdDNjkzLjYgMjcxLjAgNjk0LjAgMjc0LjQgNjk0LjAgMjc3LjhDNjkzLjkgMjgxLjMgNjkzLjYgMjg0LjggNjkzLjAgMjg4LjJDNjkyLjMgMjkxLjcgNjkxLjQgMjk1LjIgNjkwLjEgMjk4LjZDNjg4LjggMzAyLjEgNjg3LjMgMzA1LjUgNjg1LjQgMzA4LjhDNjgzLjYgMzEyLjEgNjgxLjQgMzE1LjMgNjc5LjAgMzE4LjRDNjc2LjYgMzIxLjUgNjczLjkgMzI0LjUgNjcxLjAgMzI3LjNDNjY4LjIgMzMwLjEgNjY1LjAgMzMyLjcgNjYxLjcgMzM1LjJDNjU4LjQgMzM3LjYgNjU0LjkgMzM5LjkgNjUxLjMgMzQxLjlDNjQ3LjcgMzQzLjkgNjQ0LjAgMzQ1LjcgNjQwLjAgMzQ3LjNDNjM1LjkgMzQ5LjAgNjMxLjMgMzUwLjYgNjI2LjkgMzUxLjhDNjIyLjUgMzUzLjAgNjE4LjAgMzUzLjkgNjEzLjYgMzU0LjZDNjA5LjIgMzU1LjMgNjA0LjcgMzU1LjcgNjAwLjMgMzU1LjhDNTk2LjAgMzU2LjAgNTkxLjYgMzU1LjggNTg3LjQgMzU1LjRDNTgzLjMgMzU1LjAgNTc5LjIgMzU0LjIgNTc1LjMgMzUzLjNDNTcxLjQgMzUyLjMgNTY3LjYgMzUxLjAgNTY0LjEgMzQ5LjVDNTYwLjYgMzQ4LjEgNTU3LjIgMzQ2LjMgNTU0LjIgMzQ0LjNDNTUxLjEgMzQyLjMgNTQ4LjMgMzQwLjEgNTQ1LjggMzM3LjdDNTQzLjMgMzM1LjMgNTQxLjEgMzMyLjYgNTM5LjIgMzI5LjhDNTM3LjMgMzI3LjEgNTM1LjcgMzI0LjEgNTM0LjQgMzIxLjBDNTMzLjIgMzE3LjkgNTMyLjIgMzE0LjYgNTMxLjcgMzExLjNDNTMxLjEgMzA4LjAgNTMwLjkgMzA0LjUgNTMxLjAgMzAxLjBDNTMxLjEgMjk3LjUgNTMxLjYgMjk0LjAgNTMyLjQgMjkwLjRDNTMzLjIgMjg2LjkgNTM0LjQgMjgzLjMgNTM1LjkgMjc5LjhDNTM3LjQgMjc2LjMgNTM5LjIgMjcyLjggNTQxLjQgMjY5LjRDNTQzLjUgMjY1LjkgNTQ1LjkgMjYyLjYgNTQ4LjYgMjU5LjRDNTUxLjQgMjU2LjIgNTU0LjQgMjUzLjAgNTU3LjYgMjUwLjFDNTYwLjggMjQ3LjIgNTY0LjMgMjQ0LjMgNTY4LjAgMjQxLjhDNTcxLjYgMjM5LjIgNTc1LjUgMjM2LjcgNTc5LjYgMjM0LjVDNTgzLjYgMjMyLjQgNTg4LjAgMjMwLjMgNTkyLjAgMjI4LjdDNTk2LjEgMjI3LjAgNTk5LjkgMjI1LjggNjAzLjkgMjI0LjdDNjA3LjkgMjIzLjYgNjEyLjEgMjIyLjggNjE2LjEgMjIyLjNDNjIwLjIgMjIxLjggNjI0LjMgMjIxLjUgNjI4LjMgMjIxLjVDNjMyLjMgMjIxLjUgNjM2LjMgMjIxLjggNjQwLjIgMjIyLjRDNjQ0LjEgMjIyLjkgNjQ3LjkgMjIzLjggNjUxLjUgMjI0LjhDNjU1LjEgMjI1LjkgNjU4LjYgMjI3LjMgNjYxLjkgMjI4LjlDNjY1LjIgMjMwLjUgNjY4LjMgMjMyLjMgNjcxLjIgMjM0LjRDNjc0LjEgMjM2LjQgNjc2LjggMjM4LjcgNjc5LjEgMjQxLjJDNjgxLjUgMjQzLjYgNjgzLjcgMjQ2LjMgNjg1LjUgMjQ5LjFDNjg3LjQgMjUxLjkgNjg4LjkgMjU0LjkgNjkwLjIgMjU4LjBaIiBmaWxsPSIjQkVERkU4Ii8+CiAgPC9nPgogIDxnIGZpbGw9IiMzRTM3MkYiPgogICAgPGVsbGlwc2UgY3g9IjM1Mi44IiBjeT0iNzY3LjQiIHJ4PSIxOS40IiByeT0iMjkuMyIgdHJhbnNmb3JtPSJyb3RhdGUoLTE0LjEgMzUyLjggNzY3LjQpIi8+CiAgICA8ZWxsaXBzZSBjeD0iNDA4LjMiIGN5PSI3ODMuNyIgcng9IjE5IiByeT0iMjcuMiIgdHJhbnNmb3JtPSJyb3RhdGUoLTE2IDQwOC4zIDc4My43KSIvPgogICAgPGVsbGlwc2UgY3g9IjU4My42IiBjeT0iNzc5LjIiIHJ4PSIxOC40IiByeT0iMjMuMyIgdHJhbnNmb3JtPSJyb3RhdGUoLTMxLjIgNTgzLjYgNzc5LjIpIi8+CiAgICA8ZWxsaXBzZSBjeD0iNjM2LjEiIGN5PSI3NjQuMSIgcng9IjE5LjQiIHJ5PSIyOCIgdHJhbnNmb3JtPSJyb3RhdGUoLTI2LjMgNjM2LjEgNzY0LjEpIi8+CiAgICA8cGF0aCBkPSJNNzQ4IDUyMiBMODE0IDU1MSBMNzQ4IDU4MCBaIi8+CiAgPC9nPgogIDxnIGNsaXAtcGF0aD0idXJsKCN3Yi1ib2R5KSI+CiAgICA8cmVjdCB4PSIxNzIiIHk9IjE3MyIgd2lkdGg9IjY4MCIgaGVpZ2h0PSI2ODAiIGZpbGw9IiNENjk5MkYiLz4KICAgIDxwYXRoIGZpbGw9IiNFREIzNDciIGQ9Ik0xNzIgMTczIEg4NTIgVjU4Mi4yIEgxNzIgWiIvPgogICAgPGVsbGlwc2UgY3g9IjQ4NC40IiBjeT0iNTgyLjIiIHJ4PSIyNDkuOCIgcnk9IjE0OS45IiBmaWxsPSIjRURCMzQ3Ii8+CiAgICA8ZyBmaWxsPSIjM0UzNzJGIj4KICAgIDxwYXRoIGQ9Ik0zNjAuMCAyNjAuOCBBMjM0LjggMjg5LjYgMCAwIDEgMzYwLjAgODQwLjAgTDMzOS41IDgwOC4wIEExOTcuOCAyNTcuMSAwIDAgMCAzMzkuNSAyOTMuOCBaIi8+CiAgICA8cGF0aCBkPSJNNDg5LjAgMjU5LjAgQTIxOS44IDI5MC44IDAgMCAxIDQ4OS4wIDg0MC42IEw0NTMuNCA4MjUuOSBBMjAwLjggMjc2LjUgMCAwIDAgNDUzLjQgMjcyLjkgWiIvPgogICAgPC9nPgogIDwvZz4KICA8cGF0aCBkPSJNNzU0LjAgNTUyLjBDNzU0LjAgNTY0LjMgNzUzLjMgNTc3LjcgNzUyLjAgNTg5LjBDNzUwLjYgNjAwLjMgNzQ4LjYgNjEwLjEgNzQ1LjkgNjIwLjBDNzQzLjIgNjI5LjggNzM5LjggNjM5LjIgNzM1LjggNjQ4LjJDNzMxLjggNjU3LjIgNzI3LjEgNjY1LjkgNzIxLjggNjc0LjBDNzE2LjYgNjgyLjIgNzEwLjYgNjkwLjAgNzA0LjIgNjk3LjRDNjk3LjcgNzA0LjcgNjkwLjYgNzExLjYgNjgyLjkgNzE4LjFDNjc1LjMgNzI0LjUgNjY3LjEgNzMwLjUgNjU4LjQgNzM2LjBDNjQ5LjcgNzQxLjQgNjQwLjQgNzQ2LjQgNjMwLjcgNzUwLjlDNjIxLjAgNzU1LjMgNjEwLjggNzU5LjMgNjAwLjEgNzYyLjZDNTg5LjQgNzY2LjAgNTc4LjMgNzY4LjkgNTY2LjYgNzcxLjFDNTU0LjkgNzczLjQgNTQzLjMgNzc1LjEgNTI5LjkgNzc2LjNDNTE2LjQgNzc3LjQgNTAwLjYgNzc4LjAgNDg2LjAgNzc4LjBDNDcxLjQgNzc4LjAgNDU1LjYgNzc3LjQgNDQyLjEgNzc2LjNDNDI4LjcgNzc1LjEgNDE3LjEgNzczLjQgNDA1LjQgNzcxLjFDMzkzLjcgNzY4LjkgMzgyLjYgNzY2LjAgMzcxLjkgNzYyLjZDMzYxLjIgNzU5LjMgMzUxLjAgNzU1LjMgMzQxLjMgNzUwLjlDMzMxLjYgNzQ2LjQgMzIyLjMgNzQxLjQgMzEzLjYgNzM2LjBDMzA0LjkgNzMwLjUgMjk2LjcgNzI0LjUgMjg5LjEgNzE4LjFDMjgxLjQgNzExLjYgMjc0LjMgNzA0LjcgMjY3LjggNjk3LjRDMjYxLjQgNjkwLjAgMjU1LjQgNjgyLjIgMjUwLjIgNjc0LjBDMjQ0LjkgNjY1LjkgMjQwLjIgNjU3LjIgMjM2LjIgNjQ4LjJDMjMyLjIgNjM5LjIgMjI4LjggNjI5LjggMjI2LjEgNjIwLjBDMjIzLjQgNjEwLjEgMjIxLjQgNjAwLjMgMjIwLjAgNTg5LjBDMjE4LjcgNTc3LjcgMjE4LjAgNTY0LjMgMjE4LjAgNTUyLjBDMjE4LjAgNTM5LjcgMjE4LjcgNTI2LjMgMjIwLjAgNTE1LjBDMjIxLjQgNTAzLjcgMjIzLjQgNDkzLjkgMjI2LjEgNDg0LjBDMjI4LjggNDc0LjIgMjMyLjIgNDY0LjggMjM2LjIgNDU1LjhDMjQwLjIgNDQ2LjggMjQ0LjkgNDM4LjEgMjUwLjIgNDMwLjBDMjU1LjQgNDIxLjggMjYxLjQgNDE0LjAgMjY3LjggNDA2LjZDMjc0LjMgMzk5LjMgMjgxLjQgMzkyLjQgMjg5LjEgMzg1LjlDMjk2LjcgMzc5LjUgMzA0LjkgMzczLjUgMzEzLjYgMzY4LjBDMzIyLjMgMzYyLjYgMzMxLjYgMzU3LjYgMzQxLjMgMzUzLjFDMzUxLjAgMzQ4LjcgMzYxLjIgMzQ0LjcgMzcxLjkgMzQxLjRDMzgyLjYgMzM4LjAgMzkzLjcgMzM1LjEgNDA1LjQgMzMyLjlDNDE3LjEgMzMwLjYgNDI4LjcgMzI4LjkgNDQyLjEgMzI3LjdDNDU1LjYgMzI2LjYgNDcxLjQgMzI2LjAgNDg2LjAgMzI2LjBDNTAwLjYgMzI2LjAgNTE2LjQgMzI2LjYgNTI5LjkgMzI3LjdDNTQzLjMgMzI4LjkgNTU0LjkgMzMwLjYgNTY2LjYgMzMyLjlDNTc4LjMgMzM1LjEgNTg5LjQgMzM4LjAgNjAwLjEgMzQxLjRDNjEwLjggMzQ0LjcgNjIxLjAgMzQ4LjcgNjMwLjcgMzUzLjFDNjQwLjQgMzU3LjYgNjQ5LjcgMzYyLjYgNjU4LjQgMzY4LjBDNjY3LjEgMzczLjUgNjc1LjMgMzc5LjUgNjgyLjkgMzg1LjlDNjkwLjYgMzkyLjQgNjk3LjcgMzk5LjMgNzA0LjIgNDA2LjZDNzEwLjYgNDE0LjAgNzE2LjYgNDIxLjggNzIxLjggNDMwLjBDNzI3LjEgNDM4LjEgNzMxLjggNDQ2LjggNzM1LjggNDU1LjhDNzM5LjggNDY0LjggNzQzLjIgNDc0LjIgNzQ1LjkgNDg0LjBDNzQ4LjYgNDkzLjkgNzUwLjYgNTAzLjcgNzUyLjAgNTE1LjBDNzUzLjMgNTI2LjMgNzU0LjAgNTM5LjcgNzU0LjAgNTUyLjBaIiBmaWxsPSJub25lIiBzdHJva2U9IiMzRTM3MkYiIHN0cm9rZS13aWR0aD0iMTYiLz4KICA8ZyBmaWxsPSIjM0UzNzJGIj48Y2lyY2xlIGN4PSIyNzQuNSIgY3k9IjUwNyIgcj0iMTQiLz48Y2lyY2xlIGN4PSI0MDEuNSIgY3k9IjUwNyIgcj0iMTQiLz48L2c+CiAgPGcgc3Ryb2tlPSIjM0UzNzJGIj48cGF0aCBkPSJNMzA3IDU0Ni41IEgzNjIiIHN0cm9rZS13aWR0aD0iMTQiIHN0cm9rZS1saW5lY2FwPSJyb3VuZCIvPjwvZz4KPC9zdmc+Cg==",
  library: {
    instructions: "~/.config/workbee/managed/AGENTS.md",
    mcp: "~/.config/workbee/managed/mcp.json",
    mcpFormat: "claude",
    skills: "~/.config/workbee/managed/skills",
  },
  notice:
    "After syncing, restart an idle broker to pick up the new model; finish running bees first, then run `workbee broker restart`. " +
    "MCP servers from the Magpie Library are available to scout and verifier by default; grant one to editor with [mcp.policy.<name>] in config.toml. " +
    "The gateway key is stored in plaintext as [llm] api_key (masked by WorkBee); Disconnect or `magpie uninstall` restores config.toml. " +
    "同步後請重啟閒置 broker；有工蜂執行中時請完成後執行 workbee broker restart。Library 的 MCP 預設只給 scout／verifier，editor 需在 config.toml 寫 [mcp.policy.<name>]。",
};

function validateBaseUrl(value) {
  if (typeof value !== "string" || value.length === 0) {
    throw new Error("connect: gateway.v1 is required");
  }
  if (/[\u0000-\u0020\u007f]/.test(value)) {
    throw new Error("connect: gateway.v1 must not contain whitespace or control characters");
  }
  const match = /^(https?):\/\/([^/?#]+)([^?#]*)?([?#].*)?$/.exec(value);
  if (!match) {
    throw new Error("connect: gateway.v1 must be an http or https URL");
  }
  const scheme = match[1];
  const authority = match[2];
  const rawPath = match[3] || "";
  const suffix = match[4] || "";
  if (!authority || authority.includes("@")) {
    throw new Error("connect: gateway.v1 must not embed credentials");
  }
  let host;
  let port;
  if (authority.startsWith("[")) {
    const close = authority.indexOf("]");
    if (close < 0) {
      throw new Error("connect: gateway.v1 has an invalid host");
    }
    host = authority.slice(0, close + 1);
    port = authority.slice(close + 1);
  } else {
    const colon = authority.lastIndexOf(":");
    host = colon < 0 ? authority : authority.slice(0, colon);
    port = colon < 0 ? "" : authority.slice(colon);
    if (host.includes(":")) {
      throw new Error("connect: gateway.v1 has an invalid host");
    }
  }
  if (!host || (port && !/^:\d+$/.test(port))) {
    throw new Error("connect: gateway.v1 has an invalid host or port");
  }
  if (suffix.startsWith("?")) {
    throw new Error("connect: gateway.v1 must not contain a query string");
  }
  return scheme + "://" + authority + rawPath.replace(/\/$/, "") + suffix;
}

function validateModelId(value) {
  if (typeof value !== "string" || value.trim().length === 0) {
    throw new Error("connect: model.id is required");
  }
  if (/[\u0000-\u001f\u007f"\\[\]#]/.test(value)) {
    throw new Error("connect: model.id contains forbidden characters");
  }
  if (value.trim() !== value) {
    throw new Error("connect: model.id must not have leading or trailing whitespace");
  }
  if (value.length > 256) {
    throw new Error("connect: model.id is too long");
  }
  return value;
}

function validateApiKey(value) {
  if (typeof value !== "string" || value.length === 0) {
    throw new Error("connect: gateway.key is required");
  }
  if (!/^[\x21-\x7e]+$/.test(value)) {
    throw new Error("connect: gateway.key must be printable without whitespace");
  }
  return value;
}

export function connect(input) {
  const gateway = input ? input.gateway : null;
  const model = input ? input.model : null;
  if (!gateway || !gateway.v1) throw new Error("connect: gateway.v1 is required");
  if (!gateway.key) throw new Error("connect: gateway.key is required");
  if (!model || !model.id) throw new Error("connect: model.id is required");
  const baseUrl = validateBaseUrl(gateway.v1);
  validateModelId(model.id);
  const key = validateApiKey(gateway.key);
  return {
    "llm.base_url": baseUrl,
    "llm.protocol": "openai_chat",
    "llm.api_key": key,
  };
}

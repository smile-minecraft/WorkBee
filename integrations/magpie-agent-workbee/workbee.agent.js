// workbee.agent.js - Magpie moejs sandbox descriptor
export const agent = {
  id: "workbee",
  name: "WorkBee",
  bin: "workbee",
  dir: "~/.config/workbee",
  config: "~/.config/magpie-workbee/selection.json",
  format: "json",
  model: "model",
  ua: ["workbee"],
  wsl: true,
  icon: "data:image/svg+xml,%3csvg%20xmlns%3d%22http://www.w3.org/2000/svg%22%20viewBox%3d%220%200%2064%2064%22%20role%3d%22img%22%20aria-label%3d%22WorkBee%22%3e%0a%20%20%3crect%20width%3d%2264%22%20height%3d%2264%22%20rx%3d%2214%22%20fill%3d%22%231f2937%22/%3e%0a%20%20%3cg%20fill%3d%22%23fbbf24%22%3e%0a%20%20%20%20%3cellipse%20cx%3d%2232%22%20cy%3d%2236%22%20rx%3d%2217%22%20ry%3d%2213%22/%3e%0a%20%20%20%20%3cpath%20d%3d%22M22%2030h20%22%20stroke%3d%22%231f2937%22%20stroke-width%3d%223%22/%3e%0a%20%20%20%20%3cpath%20d%3d%22M23%2039h18%22%20stroke%3d%22%231f2937%22%20stroke-width%3d%223%22/%3e%0a%20%20%3c/g%3e%0a%20%20%3cpath%20d%3d%22M25%2023c2-5%205-7%207-8s5%203%207-8%22%20fill%3d%22none%22%20stroke%3d%22%23fbbf24%22%20stroke-width%3d%223%22%20stroke-linecap%3d%22round%22/%3e%0a%20%20%3ccircle%20cx%3d%2232%22%20cy%3d%2214%22%20r%3d%223%22%20fill%3d%22%23fbbf24%22/%3e%0a%20%20%3cpath%20d%3d%22M18%2028l-6-4M46%2028l6-4%22%20stroke%3d%22%23fbbf24%22%20stroke-width%3d%223%22%20stroke-linecap%3d%22round%22/%3e%0a%3c/svg%3e%0a",
  notice: {
    en: "After syncing, an idle broker will be restarted to pick up the new model. If a bee is running, finish it first, then run: workbee broker restart",
    zh: "同步後會嘗試重啟閒置 broker；有工蜂執行中時請完成後執行 workbee broker restart",
  },
};

export function connect(input) {
  const gateway = input && input.gateway;
  const model = input && input.model;
  const models = input && input.models;
  if (!gateway || !gateway.v1) throw new Error("connect: gateway.v1 is required");
  if (!gateway.key) throw new Error("connect: gateway.key is required");
  if (!model || !model.id) throw new Error("connect: model.id is required");
  const catalogIds = Array.isArray(models) ? models.map((m) => m && m.id).filter(Boolean) : [];
  return {
    gateway: {
      baseURL: gateway.v1,
      key: gateway.key,
    },
    model: model.id,
    metadata: {
      context: model.context || null,
    },
    catalogIds,
  };
}

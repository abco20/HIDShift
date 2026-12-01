import { expect, test } from "@playwright/test";

test.use({ locale: "en-US" });

test("settings load only for expanded profiles and paired edits can be undone", async ({ page }) => {
  await page.addInitScript(() => {
    const requests: number[][] = [];
    const values = new Map([
      ["1:1:9", 4],
      ["1:1:10", 5],
    ]);
    let deferred: (() => void) | undefined;
    let deferNextWrite = false;
    let rejectId: number | undefined;
    Object.assign(window, {
      firmware: {
        requests,
        deferWrite() {
          deferNextWrite = true;
        },
        resolveWrite() {
          deferred?.();
        },
        rejectWrite(id: number) {
          rejectId = id;
        },
      },
    });
    const device = Object.assign(new EventTarget(), {
      async open() {},
      async sendReport(_reportId: number, bytes: Uint8Array) {
        const [, requestId, opcode, , id, , scope, target] = bytes;
        requests.push(Array.from(bytes));
        const response = new Uint8Array(20);
        response.set([1, requestId, 0]);
        switch (opcode) {
          case 0x01: // Status with two connected USB keyboards.
            response.set([1, 11, 1, 0, 4, 2, 2, 2, 3, 3], 3);
            break;
          case 0x05: // Registered destination name.
            response.set([2, 15, id, 3, 4], 3);
            response.set(new TextEncoder().encode(id === 1 ? "Desk" : "Work"), 8);
            break;
          case 0x08: // USB device with a one-chunk name and a distinct profile.
            response.set([3, 15, id, id + 1, 2, 1, 0, 1, 0, 4, 0, 4, id + 1], 3);
            response.set(new TextEncoder().encode(id === 0 ? "Keys" : "Pad2"), 16);
            break;
          case 0x0b: // Management schema v1, 43 settings, hash 0xa724700e.
            response.set([6, 8, 1, 0, 43, 16, 4, 0x0e, 0x70, 0x24, 0xa7], 3);
            break;
          case 0x0c:
          case 0x0d: {
            const key = `${scope}:${target}:${id}`;
            const data = new DataView(response.buffer);
            if (opcode === 0x0d) {
              if (deferNextWrite) {
                deferNextWrite = false;
                await new Promise<void>((resolve) => { deferred = resolve; });
              }
              if (rejectId === id) {
                rejectId = undefined;
                response[2] = 6; // InvalidSetting
                break;
              }
              values.set(key, new DataView(bytes.buffer, bytes.byteOffset).getInt32(8, true));
            }
            response.set([7, 8, id, 0, scope, target], 3);
            data.setInt32(9, values.get(key) ?? 0, true);
            break;
          }
          default:
            throw new Error(`Unexpected management opcode ${opcode}`);
        }
        const report = Object.assign(new Event("inputreport"), {
          reportId: 0x11,
          data: new DataView(response.buffer),
        });
        device.dispatchEvent(report);
      },
    });
    Object.defineProperty(navigator, "hid", {
      value: Object.assign(new EventTarget(), {
        async requestDevice() { return [device]; },
      }),
    });
  });
  const callFirmware = (operation: "deferWrite" | "resolveWrite" | "rejectWrite", id?: number) =>
    page.evaluate(([name, value]) => (window as any).firmware[name](value), [operation, id] as const);
  const requests = () => page.evaluate(() => (window as any).firmware.requests as number[][]);
  const settingReads = async () => (await requests()).filter((request) => request[2] === 0x0c);
  const navigate = (name: string) =>
    page.locator(".nav-button:visible").getByText(name, { exact: true }).click();

  await page.goto("/");
  await page.getByRole("button", { name: "Connect with USB HID" }).click();
  await page.getByRole("button", { name: "Details" }).click();
  const keys = page.locator(".input-device-card").filter({ hasText: "Keys" });
  const second = page.locator(".input-device-card").filter({ hasText: "Pad2" });
  await expect(second).toBeVisible();
  expect(await settingReads()).toHaveLength(0);

  await keys.getByRole("button", { name: "Device settings" }).click();
  const group = keys.locator(".setting-group").filter({ has: page.getByRole("heading", { name: "Key remaps" }) });
  const source = group.getByRole("combobox", { name: "Source key" });
  const target = group.getByRole("combobox", { name: "Target key" });
  await expect(source).toHaveValue("4");
  await expect(target).toHaveValue("5");
  await expect(group.getByRole("button", { name: "Delete" })).toHaveCount(1);
  const firstReads = await settingReads();
  expect(firstReads.map((request) => request[4])).toEqual([8, 9, 10, 16, 28, 29, 30, 31, 32, 33]);
  expect(firstReads.every((request) => request[6] === 1 && request[7] === 1)).toBe(true);

  await callFirmware("rejectWrite", 9);
  await callFirmware("deferWrite");
  await source.selectOption("6");
  await expect(source).toHaveValue("6");
  await expect(keys.getByRole("combobox", { name: "Physical layout" })).toBeEnabled();
  await callFirmware("resolveWrite");
  await expect(page.getByRole("status").filter({ hasText: "InvalidSetting" })).toBeVisible();
  await expect(source).toHaveValue("4");

  await callFirmware("rejectWrite", 10);
  await group.getByRole("button", { name: "Delete" }).click();
  await expect(page.getByRole("status").filter({ hasText: "InvalidSetting" })).toBeVisible();
  await expect(source).toHaveValue("4");
  await expect(target).toHaveValue("5");

  await group.getByRole("button", { name: "Delete" }).click();
  await expect(source).toHaveCount(0);
  await page.getByRole("button", { name: "Undo" }).click();
  await expect(source).toHaveValue("4");
  await expect(target).toHaveValue("5");

  await group.getByRole("button", { name: "+ Add rule" }).click();
  await source.nth(1).selectOption("6");
  await target.nth(1).selectOption("7");
  await group.getByRole("button", { name: "Save", exact: true }).click();
  await expect(group.getByRole("button", { name: "Delete" })).toHaveCount(2);
  await expect(source.nth(1)).toHaveValue("6");
  await expect(target.nth(1)).toHaveValue("7");

  await navigate("Home");
  await page.getByRole("button", { name: "Details" }).click();
  await expect(target.nth(1)).toHaveValue("7");
  expect(await settingReads()).toEqual(firstReads);
  const opcodes = (await requests()).map((request) => request[2]);
  expect(opcodes.filter((opcode) => opcode === 0x01)).toHaveLength(1);
  expect(opcodes.filter((opcode) => opcode === 0x08)).toHaveLength(2);
  expect(opcodes.filter((opcode) => opcode === 0x0b)).toHaveLength(1);
  expect(opcodes.filter((opcode) => opcode === 0x05)).toHaveLength(2);

  await navigate("Destinations");
  const destinations = page.locator("section").filter({
    has: page.getByRole("heading", { name: "Per-destination keyboard" }),
  });
  const desk = destinations.getByRole("button", { name: "Desk" });
  await expect(desk).toBeVisible();
  expect(await settingReads()).toEqual(firstReads);
  await desk.click();
  await expect(destinations.getByRole("combobox", { name: "Operating system" })).toBeVisible();
  await expect(destinations.getByRole("button", { name: "Delete" })).toHaveCount(0);
  const destinationReads = (await settingReads()).slice(firstReads.length);
  expect(destinationReads).toHaveLength(19);
  expect(destinationReads.every((request) => request[6] === 2 && request[7] === 1)).toBe(true);

  await navigate("Home");
  await navigate("Destinations");
  await expect(destinations.getByRole("combobox", { name: "Operating system" })).toBeVisible();
  expect(await settingReads()).toEqual([...firstReads, ...destinationReads]);
});

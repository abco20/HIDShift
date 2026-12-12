import { expect, test } from "@playwright/test";

test.use({ locale: "en-US" });

test("settings load in batches for visible targets and paired edits can be undone", async ({ page }) => {
  await page.addInitScript(() => {
    const requests: number[][] = [];
    const values = new Map([
      ["1:1:9", 4],
      ["1:1:10", 5],
    ]);
    // Schema order and packed widths, indexed by the target scope.
    const batchFields = [
      [[1, 8], [2, 1], [3, 1], [5, 8], [6, 8], [7, 8], [15, 8]],
      [[8, 2], [9, 8], [10, 8], [11, 16], [12, 16], [13, 16], [14, 16], [16, 16],
        [28, 8], [29, 8], [30, 8], [31, 8], [32, 8], [33, 8], [34, 16], [35, 16]],
      [[17, 2], [18, 2], [19, 1], [20, 8], [21, 8], [22, 16], [23, 16],
        [24, 16], [25, 16], [26, 16], [27, 16], [36, 8], [37, 8], [38, 8],
        [39, 8], [40, 8], [41, 8], [42, 16], [43, 16]],
    ];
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
            response.set([3, 15, id, id + 1, id === 0 ? 2 : 6, 1, 0, 1, 0, 4, 0, 4, id + 1], 3);
            response.set(new TextEncoder().encode(id === 0 ? "Keys" : "Pad2"), 16);
            break;
          case 0x0b: // Settings schema v2, 42 settings, hash 0x2e4a41f3.
            response.set([6, 8, 2, 0, 42, 16, 4, 0xf3, 0x41, 0x4a, 0x2e], 3);
            break;
          case 0x10: // BLE slot 1 active, both BLE slots ready, Wired unavailable.
            response.set([9, 14, 1, 1, 1, 1, 0, 0, 3], 3);
            break;
          case 0x11: // No Mirror candidates.
            response[2] = 7;
            break;
          case 0x17: {
            const [scope, target, start] = bytes.slice(4, 7);
            response.set([12, 15, (scope << 4) | target, start], 3);
            let bit = 0;
            for (const [id, width] of batchFields[scope].slice(start)) {
              if (bit + width > 104) break;
              const value = values.get(`${scope}:${target}:${id}`) ?? 0;
              for (let shift = 0; shift < width; shift++, bit++) {
                response[7 + (bit >> 3)] |= ((value >> shift) & 1) << (bit % 8);
              }
            }
            break;
          }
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
  const lastWrite = async () =>
    (await requests()).filter((request) => request[2] === 0x0d).at(-1)?.slice(4, 9);
  const settingReads = async () => (await requests()).filter((request) => request[2] === 0x17);
  const navigate = (name: string) =>
    page.locator(".nav-button:visible").getByText(name, { exact: true }).click();

  await page.goto("/");
  await page.getByRole("button", { name: "Connect with USB HID" }).click();
  await page.getByRole("button", { name: "Details" }).click();
  const keys = page.locator(".input-device-card").filter({ hasText: "Keys" });
  const second = page.locator(".input-device-card").filter({ hasText: "Pad2" });
  await expect(second).toBeVisible();
  await page.getByText("Test input on this computer").click();
  const pad = page.getByRole("button", { name: "Input test area" });
  await pad.click();
  await pad.press("h");
  await expect(pad).toContainText("KeyH");
  await pad.press("Escape");
  await expect(pad).not.toContainText("KeyH");
  expect(await settingReads()).toHaveLength(0);

  await expect(page.locator(".settings-panel")).toHaveCount(0);
  await keys.getByRole("button", { name: "Customize" }).click();
  const input = page.getByRole("combobox", { name: "Input device" });
  const scope = page.getByRole("combobox", { name: "Apply to" });
  await expect(input).toHaveValue("1");
  await expect(scope).toHaveValue("all");
  const group = page.locator(".setting-group").filter({ has: page.getByRole("heading", { name: "Key remaps" }) });
  const source = group.getByRole("combobox", { name: "Source key" });
  const target = group.getByRole("combobox", { name: "Target key" });
  await expect(source).toHaveValue("4");
  await expect(target).toHaveValue("5");
  await expect(group.getByRole("button", { name: "Delete" })).toHaveCount(1);
  const firstReads = await settingReads();
  expect(firstReads.map((request) => request.slice(4, 7))).toEqual([[1, 1, 0], [1, 1, 8]]);

  await callFirmware("rejectWrite", 9);
  await callFirmware("deferWrite");
  await source.selectOption("6");
  await expect(source).toHaveValue("6");
  await expect(page.getByRole("status").filter({ hasText: "Saving" })).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Physical layout" })).toBeEnabled();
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
  await source.nth(1).selectOption("4");
  await target.nth(1).selectOption("7");
  await expect(group.getByRole("alert")).toContainText("already assigned");
  await expect(group.getByRole("button", { name: "Save", exact: true })).toBeDisabled();
  await source.nth(1).selectOption("6");
  await group.getByRole("button", { name: "Save", exact: true }).click();
  await expect(group.getByRole("button", { name: "Delete" })).toHaveCount(2);
  await expect(source.nth(1)).toHaveValue("6");
  await expect(target.nth(1)).toHaveValue("7");

  await navigate("Home");
  await page.getByRole("button", { name: "Details" }).click();
  await keys.getByRole("button", { name: "Customize" }).click();
  await expect(target.nth(1)).toHaveValue("7");
  expect(await settingReads()).toEqual(firstReads);
  const opcodes = (await requests()).map((request) => request[2]);
  expect(opcodes.filter((opcode) => opcode === 0x01)).toHaveLength(1);
  expect(opcodes.filter((opcode) => opcode === 0x08)).toHaveLength(2);
  expect(opcodes.filter((opcode) => opcode === 0x0b)).toHaveLength(1);
  expect(opcodes.filter((opcode) => opcode === 0x05)).toHaveLength(2);
  expect(opcodes.filter((opcode) => opcode === 0x10)).toHaveLength(1);

  await navigate("Destinations");
  await expect(page.locator(".settings-panel")).toHaveCount(0);
  expect(await settingReads()).toEqual(firstReads);
  const desk = page.locator(".row").filter({ has: page.getByText("Desk", {exact:true}) });
  await desk.getByRole("button", { name: "More actions for Desk" }).click();
  await desk.getByRole("button", { name: "Open in Customize" }).click();
  await expect(scope).toHaveValue("1");
  await expect(page.getByRole("combobox", { name: "Operating system" })).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Physical layout" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Delete" })).toHaveCount(0);
  const destinationReads = (await settingReads()).slice(firstReads.length);
  expect(destinationReads.map((request) => request.slice(4, 7))).toEqual([[2, 1, 0], [2, 1, 10]]);

  await navigate("Home");
  await navigate("Destinations");
  await expect(page.getByRole("combobox", { name: "Operating system" })).toHaveCount(0);
  expect(await settingReads()).toEqual([...firstReads, ...destinationReads]);
  await navigate("Customize");
  await expect(page.getByRole("combobox", { name: "Operating system" })).toBeVisible();
  await expect(scope).toHaveValue("1");
  await expect(page.getByRole("combobox", { name: "Preview input" })).toHaveValue("1");
  await page.getByRole("combobox", { name: "Operating system" }).selectOption("2");
  await expect.poll(lastWrite).toEqual([17, 0, 2, 1, 2]);
  await page.getByText("Preview key mapping").click();
  const preview = page.locator(".key-preview");
  await preview.getByRole("button", { name: "A", exact: true }).click();
  await expect(preview.locator("output")).toHaveText("A → B → B");
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await scope.selectOption("all");
  await expect(source.first()).toHaveValue("4");
  await page.getByText("Preview key mapping").click();
  await page.getByRole("button", {name: "Record source key"}).first().click();
  await page.keyboard.press("z");
  await expect(source.first()).toHaveValue("29");
  await expect.poll(lastWrite).toEqual([9, 0, 1, 1, 29]);
  await expect(preview.locator("output")).toHaveText("A → A");
  await expect(page.getByRole("button", {name: "Undo"})).toBeEnabled();

  await page.getByRole("button", {name: "Device button", exact:true}).click();
  await page.getByRole("combobox", { name: "Short press", exact: true }).selectOption("1");
  await expect.poll(lastWrite).toEqual([5, 0, 0, 0, 1]);
  await expect(page.getByRole("combobox", {name: "Startup destination"})).toHaveCount(0);
  await navigate("Settings");
  await expect(page.getByRole("combobox", {name: "Short press", exact:true})).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Settings", exact: true })).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Startup destination" })).toBeEnabled();
  await expect(page.getByRole("combobox", { name: "Startup destination" }).locator('option[value="8"]')).toHaveText("Slot 8");
  const globalReads = (await settingReads()).slice(firstReads.length + destinationReads.length);
  expect(globalReads.map((request) => request.slice(4, 7))).toEqual([[0, 0, 0]]);
  expect((await requests()).filter((request) => request[2] === 0x0c)).toHaveLength(0);
  await navigate("Inputs");
  await second.getByRole("button", { name: "Customize" }).click();
  await expect(input).toHaveValue("2");
  await expect(page.getByRole("slider", { name: "Pointer speed" })).toBeVisible();
  await expect(scope).toHaveCount(0);
  await page.getByRole("button", { name: "Keyboard", exact: true }).click();
  await expect(input).toHaveValue("2");
  await expect(page.getByRole("combobox", { name: "Physical layout" })).toBeVisible();
  await expect(page.getByRole("slider", { name: "Pointer speed" })).toHaveCount(0);
});

test("an older settings schema leaves destination status available", async ({ page }) => {
  const requests: number[] = [];
  await page.exposeFunction("recordManagementOpcode", (opcode: number) => requests.push(opcode));
  await page.addInitScript(() => {
    const device = Object.assign(new EventTarget(), {
      async open() {},
      async sendReport(_reportId: number, bytes: Uint8Array) {
        const [, requestId, opcode] = bytes;
        await (window as any).recordManagementOpcode(opcode);
        const response = new Uint8Array(20);
        response.set([1, requestId, 0]);
        switch (opcode) {
          case 0x01: // Status.
            response.set([1, 11, 0, 0, 4], 3);
            break;
          case 0x0b: // Older settings schema.
            response.set([6, 8, 1, 0, 43, 16, 4, 0xe9, 0xbf, 0xbd, 0x2e], 3);
            break;
          case 0x10: // Wired selected and still connecting.
            response.set([9, 14, 0, 0, 0xff, 0, 1], 3);
            break;
          default:
            throw new Error(`Unexpected management opcode ${opcode}`);
        }
        device.dispatchEvent(Object.assign(new Event("inputreport"), {
          reportId: 0x11,
          data: new DataView(response.buffer),
        }));
      },
    });
    Object.defineProperty(navigator, "hid", {
      value: Object.assign(new EventTarget(), {
        async requestDevice() { return [device]; },
      }),
    });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Connect with USB HID" }).click();
  await expect.poll(() => requests).toContain(0x10);
  await expect(page.locator(".connection-state")).toContainText("Waiting");
  await page.locator(".nav-button:visible").getByText("Settings", { exact: true }).click();
  await expect(page.getByText("The device and app use different settings schemas.", { exact: false })).toBeVisible();
  expect(requests).not.toContain(0x17);
});

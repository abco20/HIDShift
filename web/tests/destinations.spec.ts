import { expect, test } from "@playwright/test";

test.use({ locale: "en-US" });

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => {
    const names = ["", "Desk", "Travel", "PC3", "PC4", "PC5", "PC6", "PC7", "PC8"];
    const flags = [0, 0x0f, 0x19, 9, 9, 9, 9, 9, 0];
    const pairingRequests: number[] = [];
    Object.assign(window, { pairingRequests });
    const device = Object.assign(new EventTarget(), {
      async open() {},
      async sendReport(_reportId: number, bytes: Uint8Array) {
        const [, requestId, opcode, , host, length] = bytes;
        const response = new Uint8Array(20);
        response.set([1, requestId, 0]);
        switch (opcode) {
          case 0x01: // Ready slot 1, paused slot 2.
            response.set([1, 15, 1, 0, 8, 0, 0, 0, ...flags.slice(1)], 3);
            break;
          case 0x03: // Another client bonded the final slot after the status read.
            pairingRequests.push(host);
            flags[8] = 9;
            response.set([3, 1, 15, 1, 0, 8, 0, 0, 0, ...flags.slice(1)], 2);
            break;
          case 0x05:
          case 0x06: {
            if (opcode === 0x06) {
              names[host] = new TextDecoder().decode(bytes.slice(6, 6 + length));
              await (window as any).recordRename(host, names[host]);
            }
            const name = new TextEncoder().encode(names[host]);
            const source = opcode === 0x06 ? 2 : 1;
            response.set([2, 15, host, flags[host] | (source << 4), name.length], 3);
            response.set(name, 8);
            break;
          }
          case 0x0b: // Settings schema v2.
            response.set([6, 8, 2, 0, 42, 16, 4, 0xf3, 0x41, 0x4a, 0x2e], 3);
            break;
          case 0x0e:
            response.set([8, 10, host], 3);
            break;
          case 0x10: // BLE slot 1 active and Wired ready.
            response.set([9, 14, 1, 1, 1, 1, 0, 1, 1], 3);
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
  await page.locator(".nav-button:visible").getByText("Destinations", { exact: true }).click();
});

test("adding a destination uses the free slot and handles a concurrent bond", async ({ page }) => {
  const add = page.getByRole("button", { name: "Add destination" });
  await add.click();
  await expect(page.getByText(/This destination is already paired/)).toBeVisible();
  await expect(page.getByText(/All slots are full/)).toBeVisible();
  await expect(add).toBeDisabled();
  expect(await page.evaluate(() => (window as any).pairingRequests)).toEqual([8]);
});

test("ready and paused Bluetooth hosts can be renamed inline", async ({ page }) => {
  const writes: Array<[number, string]> = [];
  await page.exposeFunction("recordRename", (host: number, name: string) => writes.push([host, name]));
  const row = (name: string) => page.locator(".row").filter({ has: page.getByText(name, { exact: true }) });
  const input = page.getByRole("textbox", { name: "Display name" });
  await expect(page.getByRole("button", { name: "Rename" })).toHaveCount(7);
  await expect(row("Wired USB").getByRole("button", { name: "Rename" })).toHaveCount(0);

  await row("Desk").getByRole("button", { name: "Rename" }).click();
  await expect(input).toBeFocused();
  await expect(input).toHaveValue("Desk");
  await expect(input).toHaveAttribute("maxlength", "12");
  await input.fill("作業PC");
  await input.press("Enter");
  await expect(page.getByRole("alert")).toHaveText("Use up to 12 printable ASCII characters");
  expect(writes).toEqual([]);
  await input.fill("  Main PC  ");
  await input.press("Enter");
  await expect(input).toHaveCount(0);
  await expect(row("Main PC")).toBeVisible();

  await row("Travel").getByRole("button", { name: "Rename" }).click();
  await expect(input).toHaveValue("Travel");
  await input.fill("Discarded");
  await input.press("Escape");
  await expect(input).toHaveCount(0);
  await row("Travel").getByRole("button", { name: "Rename" }).click();
  await expect(input).toHaveValue("Travel");
  await input.fill("Discard again");
  await page.locator(".rename-form").getByRole("button", { name: "Cancel" }).click();
  await expect(input).toHaveCount(0);
  await row("Travel").getByRole("button", { name: "Rename" }).click();
  await input.fill("Tablet");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(row("Tablet")).toBeVisible();
  expect(writes).toEqual([[1, "Main PC"], [2, "Tablet"]]);
});

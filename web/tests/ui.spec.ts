import { expect, test } from "@playwright/test";

test.beforeEach(async ({ page }) => {
  await page.goto("/");
  await expect(page.getByRole("heading", { name: "HIDShiftへ接続" })).toBeVisible();
});

test("daily navigation remains understandable while disconnected", async ({ page }) => {
  await expect(page.getByRole("heading", { name: "ホーム", exact: true })).toBeVisible();

  await page.locator(".nav-button:visible").filter({ hasText: "接続先" }).click();
  await expect(page.getByRole("heading", { name: "接続先", exact: true })).toBeVisible();

  await page.locator(".nav-button:visible").filter({ hasText: /入力/ }).click();
  await expect(page.getByRole("heading", { name: "入力機器", exact: true })).toBeVisible();

  await page.locator(".nav-button:visible").filter({ hasText: "設定" }).click();
  await expect(page.getByRole("heading", { name: "設定", exact: true })).toBeVisible();
});

test("language and theme preferences apply immediately", async ({ page }) => {
  await page.locator(".nav-button:visible").filter({ hasText: "設定" }).click();
  await page.getByRole("combobox").first().selectOption("en");
  await expect(page.getByRole("heading", { name: "Settings", exact: true })).toBeVisible();

  await page.locator(".setting-control select").nth(1).selectOption("dark");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");

  await page.reload();
  await expect(page.getByRole("heading", { name: "Home", exact: true })).toBeVisible();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
});

test("home has stable responsive screenshots", async ({ page }, testInfo) => {
  await expect(page.locator(".app-shell")).toBeVisible();
  expect(await page.screenshot({ fullPage: true, animations: "disabled" })).toMatchSnapshot(
    `home-${testInfo.project.name}.png`,
  );
});

test("setup replaces empty controls and leaves app settings accessible", async ({ page }) => {
  await expect(page.locator(".destination-choice")).toHaveCount(0);
  await page.getByText("接続できないとき", { exact: true }).click();
  await expect(page.getByText(/USBケーブル/)).toBeVisible();
  await page.locator(".nav-button:visible").getByText("カスタマイズ").click();
  await expect(page.getByRole("heading", { name: "カスタマイズ" })).toBeVisible();
  await expect(page.getByRole("button", { name: "USB HIDで接続" })).toBeVisible();
  await page.locator(".nav-button:visible").getByText("設定").click();
  await expect(page.locator(".connect-panel")).toHaveCount(0);
  await page.getByRole("button", { name: "診断とサポート" }).click();
  await expect(page.getByRole("heading", { name: "サポート" })).toBeVisible();
  await expect(page.getByRole("button", { name: "コピー" })).toHaveCount(0);
});

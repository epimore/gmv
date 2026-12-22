import { expect, test } from "@playwright/test";
import { join } from "node:path";

const fixtures = process.env.GMV_TEST_AVAI_FIXTURES;
test.use({ baseURL: "http://127.0.0.1:5174", screenshot: "off", trace: "off" });

test("开发环境：图片直传 AVAI 并比对已交付模型的输出", async ({ page }) => {
  test.skip(!fixtures || !process.env.GMV_TEST_GUARD_USER || !process.env.GMV_TEST_GUARD_PASSWORD);
  test.setTimeout(90000);
  await page.goto("/login");
  await page.getByPlaceholder("请输入用户名").fill(process.env.GMV_TEST_GUARD_USER!);
  await page.getByPlaceholder("请输入密码").fill(process.env.GMV_TEST_GUARD_PASSWORD!);
  await page.getByRole("button", { name: "安全登录" }).click();
  await expect(page).toHaveURL(/\/dashboard$/);
  try {
    await page.locator(".user-menu-trigger").click();
    await page.getByRole("menuitem", { name: "显示实验性功能" }).click();
    await page.getByRole("menuitem", { name: /智能分析/ }).click();
    const panel = page
      .locator(".glass-panel")
      .filter({ has: page.getByRole("heading", { name: "模型交付验证" }) });
    await expect(panel.getByText(/可调度节点/)).toBeVisible();
    await panel.locator('input[accept*="image/png"]').setInputFiles(join(fixtures!, "input.png"));
    await panel.getByRole("button", { name: "上传并推理" }).click();
    await expect(panel.getByText("SUCCEEDED")).toBeVisible({ timeout: 65000 });
    await expect(panel.getByText("open-squeezenet / 1 / r1")).toBeVisible();
    await expect(panel.getByText(/onnx-cpu/)).toBeVisible();
    await expect(panel.getByText("图片分类")).toBeVisible();
    await expect(panel.getByText("机翼", { exact: true })).toBeVisible();
    await expect(panel.getByText("置信度 3.35%")).toBeVisible();
    await panel.locator('input[accept=".json"]').setInputFiles(join(fixtures!, "expected.json"));
    await expect(panel.getByText(/符合基准 1000\/1000/)).toBeVisible();
    const taskId = await panel.getByText(/^ai-ui-ai-.*-infer$/).innerText();
    console.log("Verified task:", taskId);
    await page
      .getByRole("row")
      .filter({ hasText: taskId })
      .getByRole("button", { name: "结果" })
      .click();
    await expect(panel.getByText("SUCCEEDED")).toBeVisible();
    await expect(panel.getByText("机翼", { exact: true })).toBeVisible();
  } finally {
    await page.locator(".user-menu-trigger").click();
    await page.getByRole("menuitem", { name: "退出登录" }).click();
  }
});

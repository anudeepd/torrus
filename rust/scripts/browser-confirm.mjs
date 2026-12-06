import { chromium } from 'playwright'
import fs from 'node:fs'

const [url = 'http://127.0.0.1:18110', sshPort = '12340'] = process.argv.slice(2)
const screenshotDir = process.env.SCREENSHOT_DIR || '.'
const browser = await chromium.launch({ headless: true })
const report = { password: {}, keyauth: {}, consoleErrors: [], pageErrors: [] }

const attachDiagnostics = page => {
  page.on('console', message => {
    if (message.type() === 'error') report.consoleErrors.push(message.text())
  })
  page.on('pageerror', error => report.pageErrors.push(String(error)))
}

const waitForBanner = page => {
  const seen = { value: false }
  page.on('websocket', socket => {
    socket.on('framereceived', frame => {
      const payload = Buffer.isBuffer(frame.payload)
        ? frame.payload
        : Buffer.from(String(frame.payload))
      if (payload.includes(Buffer.from('mock-shell-ready'))) seen.value = true
    })
  })
  return seen
}

const connect = async (context, password, screenshot) => {
  const page = await context.newPage()
  attachDiagnostics(page)
  const banner = waitForBanner(page)
  await page.goto(url, { waitUntil: 'domcontentloaded' })
  const newTab = page.getByRole('button', { name: 'New tab' })
  if (await newTab.count()) await newTab.first().click()
  await page.getByText('SSH connection').waitFor({ timeout: 10000 })
  await page.getByTestId('host-input').fill('127.0.0.1')
  await page.getByTestId('port-input').fill(sshPort)
  await page.getByTestId('username-input').fill('tester')
  if (password) await page.getByTestId('password-input').fill(password)
  await page.getByRole('button', { name: 'Connect', exact: true }).click()
  await page.locator('.xterm').waitFor({ timeout: 15000 })
  await page.waitForTimeout(1200)
  const canvas = await page.locator('.xterm canvas').count()
  const errorText = await page.locator('[role="alert"]').allTextContents()
  await page.screenshot({ path: `${screenshotDir}/${screenshot}`, fullPage: true })
  return {
    canvas,
    bannerSeen: banner.value,
    errorText,
    url: page.url(),
    xterm: await page.locator('.xterm').count(),
    webgl: await page.evaluate(() => {
      const canvas = document.createElement('canvas')
      return Boolean(canvas.getContext('webgl2') || canvas.getContext('webgl'))
    }),
  }
}

const passwordContext = await browser.newContext()
report.password = await connect(passwordContext, 'secret', 'browser-password.png')

const keyContext = await browser.newContext()
report.keyauth = await connect(keyContext, '', 'browser-keyauth.png')

await browser.close()
console.log(JSON.stringify(report, null, 2))
if (!report.password.bannerSeen || !report.keyauth.bannerSeen) process.exit(1)
if (report.pageErrors.length > 0) process.exit(1)

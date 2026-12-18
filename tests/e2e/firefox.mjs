import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import puppeteer from "puppeteer-core";

const firefox =
  process.env.FIREFOX_BIN ||
  (process.platform === "darwin"
    ? "/Applications/Firefox.app/Contents/MacOS/firefox"
    : "/usr/bin/firefox");

if (!existsSync(firefox)) {
  throw Error("Firefox not found. Set FIREFOX_BIN to the Firefox executable.");
}

export async function launchFirefox(loopback = true, protocolTimeout) {
  const network = loopback
    ? process.platform === "darwin"
      ? "lo0"
      : "lo"
    : process.env.RTP_LOAD_INTERFACE;
  const browser = await puppeteer.launch({
    browser: "firefox",
    protocol: "webDriverBiDi",
    executablePath: firefox,
    protocolTimeout,
    headless: true,
    extraPrefsFirefox: {
      // This test uses loopback ICE. Firefox restricts local candidates
      // without capture permission. Use fake devices in this temporary profile.
      "media.navigator.streams.fake": true,
      "media.autoplay.default": 0,
      "permissions.default.microphone": 1,
      "media.peerconnection.ice.loopback": loopback,
      // On a multi-homed worker, avoid probing every Docker bridge per call.
      ...(process.env.RTP_LOAD_DEFAULT_ADDRESS_ONLY === "1"
        ? { "media.peerconnection.ice.default_address_only": true }
        : {}),
      ...(network ? { "media.peerconnection.ice.force_interface": network } : {}),
    },
  });
  assert.equal(browser.protocol, "webDriverBiDi");
  const version = await browser.version();
  assert.match(version, /firefox/i);
  console.log("Browser:", version, browser.protocol);
  return browser;
}

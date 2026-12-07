const assert = require("node:assert/strict")
const settings = require("../Settings.js")
const manifest = require("../manifest.json")

// OmaPlug shows OPEN for enabled panel plugins and summons them with "{}".
assert.ok(manifest.kinds.includes("panel"), "OmaPlug must offer OPEN for Omaclipsync")
assert.ok(require("node:fs").existsSync(require("node:path").join(__dirname, "..", manifest.entryPoints.panel)))
assert.equal(settings.panelView("{}"), "settings")
assert.equal(settings.panelView(""), "settings")
assert.equal(settings.panelView("invalid JSON"), "settings")
assert.equal(settings.panelView("null"), "settings")
assert.equal(settings.panelView('{"view":"main"}'), "main")
assert.equal(settings.panelView('{"view":"history"}'), "history")

const original = {sync: {intervalSec: 3}, filter: {mode: "whitelist", patterns: ["a"]}, history: {enabled: false}}
const before = settings.snapshot({refreshIntervalSec: 3, filterEnabled: true, historyEnabled: false, id: "io.github.infinifar.omaclipsync"})
const changed = settings.changed(before, settings.snapshot({refreshIntervalSec: 60, filterEnabled: true, historyEnabled: false}))
assert.deepEqual(changed, {refreshIntervalSec: 60})
assert.equal(settings.merge(original, changed).sync.intervalSec, 60)
assert.equal(settings.merge({sync: {intervalSec: 60, allowSensitive: true, autoApplySensitive: false}, filter: {mode: "off"}, history: {}}, {refreshIntervalSec: 90}).sync.allowSensitive, true)
assert.equal(settings.merge(original, changed).filter.mode, "whitelist")
assert.equal(original.sync.intervalSec, 3)
assert.equal(settings.merge(original, {filterEnabled: false}).filter.mode, "off")
assert.equal(settings.merge({sync: {}, filter: {mode: "off"}, history: {}}, {filterEnabled: true}).filter.mode, "blacklist")
assert.deepEqual(settings.values(original), {refreshIntervalSec: 30, filterEnabled: true, historyEnabled: false})
assert.equal(settings.merge(original, {refreshIntervalSec: 3}).sync.intervalSec, 30)

// Hiding the icon only changes the shell entry, preserving unrelated settings.
const barEntry = {id: "old", showIcon: true, refreshIntervalSec: 60, futureOption: "keep"}
assert.deepEqual(settings.inlineEntry("plugin", barEntry, null, false), {id: "plugin", showIcon: false, refreshIntervalSec: 60, futureOption: "keep"})
assert.equal(barEntry.showIcon, true)
assert.equal(settings.inlineSame(barEntry, settings.inlineEntry("plugin", barEntry, null, true)), true)
assert.equal(settings.inlineSame(barEntry, settings.inlineEntry("plugin", barEntry, null, false)), false)
assert.equal(settings.inlineSame({}, {id:"plugin", showIcon:true}), false)
const reflected = settings.inlineEntry("plugin", {showIcon: false, futureOption: "keep"}, original)
assert.deepEqual(reflected, {id: "plugin", showIcon: false, futureOption: "keep", refreshIntervalSec: 30, filterEnabled: true, historyEnabled: false})
assert.equal(Object.prototype.hasOwnProperty.call(settings.merge(original, {}), "showIcon"), false)

assert.equal(settings.merge({sync: {allowSensitive:true, autoApplySensitive:false}, filter:{}, history:{}}, {refreshIntervalSec:90}).sync.autoApplySensitive, false)

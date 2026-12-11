const path = require('path');
const fs = require('fs');
const { WardrobeClient: Client, WardrobeTransaction, relationshipRequest } = require('@wardrobe/client');

const PACKAGE_NAME = '@wardrobe/embedded';
const PACKAGE_VERSION = '0.26.1211';

// Determine native addon library name based on platform
const libName = process.platform === 'win32' ? 'wardrobe_js_ts.dll' : process.platform === 'darwin' ? 'libwardrobe_js_ts.dylib' : 'libwardrobe_js_ts.so';

// Try standard development and relative path locations
const possiblePaths = [
  path.join(__dirname, libName),
  path.join(__dirname, '../../target/release', libName),
  path.join(__dirname, '../../target/debug', libName),
  path.join(__dirname, '../target/release', libName),
  path.join(__dirname, '../target/debug', libName),
  path.join(__dirname, '../../../target/release', libName),
  path.join(__dirname, '../../../target/debug', libName)
];

let addon;

class WardrobeClient extends Client {
  static openLocal(target, accessMode) {
    if (!addon) {
      const libPath = possiblePaths.find(candidate => fs.existsSync(candidate)) || libName;
      const loaded = { exports: {} };
      process.dlopen(loaded, libPath);
      addon = loaded.exports;
    }
    return addon.NativeClient.open(target, accessMode);
  }
}

module.exports = { PACKAGE_NAME, PACKAGE_VERSION, WardrobeClient, WardrobeTransaction, relationshipRequest };

'use strict';

const { classifyConnectionTarget, DEFAULT_NETWORK_PORT } = require('./client');
const SUPPORTED_OPERATIONS = Object.freeze([
  'read',
  'upsert',
  'delete',
  'inspect',
  'count',
  'compact',
  'create',
  'alter',
  'drop',
  'backup',
  'restore',
  'grant',
  'revoke',
  'status'
]);

module.exports = {
  DEFAULT_NETWORK_PORT,
  SUPPORTED_OPERATIONS,
  classifyConnectionTarget
};

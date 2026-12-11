import type { RelationshipRequest } from '@wardrobe/client';

export { WardrobeClient, WardrobeTransaction } from '@wardrobe/client';
export type {
  AccessMode,
  ClientOptions,
  ClientTlsConfig,
  CompactRequest,
  OperationOptions,
  PaginationMetadata,
  PaginatedReadResult,
  OperationFilter,
  StorageInventory,
  StatusRequest,
  TransactionResult,
  RelationshipRequest,
  WardrobeBinaryInput,
  WardrobeDocumentValue,
  WardrobeDocument
} from '@wardrobe/client';

export declare const PACKAGE_NAME: '@wardrobe/embedded';
export declare const PACKAGE_VERSION: '0.26.1211';
export declare function relationshipRequest(
  drawerName: string,
  fieldName: string,
  targetDrawer: string
): RelationshipRequest;

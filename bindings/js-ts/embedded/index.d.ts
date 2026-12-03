import type { RelationshipRequest } from '@wardrobe/client';

export { WardrobeClient } from '@wardrobe/client';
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
  RelationshipRequest,
  WardrobeBinaryInput,
  WardrobeDocumentValue,
  WardrobeDocument
} from '@wardrobe/client';

export declare const PACKAGE_NAME: '@wardrobe/embedded';
export declare const PACKAGE_VERSION: '0.26.725';
export declare function relationshipRequest(
  drawerName: string,
  fieldName: string,
  targetDrawer: string
): RelationshipRequest;

import {
  CreateBucketCommand,
  GetObjectCommand,
  PutObjectCommand,
  S3Client,
} from "@aws-sdk/client-s3";

// All S3 access lives in this module. Path-style addressing is required by
// MinIO, which serves the bucket under the endpoint path, not a subdomain.

export type StorageConfig = {
  endpoint: string;
  region: string;
  accessKey: string;
  secretKey: string;
  bucket: string;
};

let s3: S3Client | undefined;
let bucketName: string | undefined;

export function connectStorage(config: StorageConfig): void {
  s3 = new S3Client({
    endpoint: config.endpoint,
    region: config.region,
    forcePathStyle: true,
    credentials: { accessKeyId: config.accessKey, secretAccessKey: config.secretKey },
  });
  bucketName = config.bucket;
}

function client(): S3Client {
  if (!s3) throw new Error("storage not connected");
  return s3;
}

function bucket(): string {
  if (!bucketName) throw new Error("storage not connected");
  return bucketName;
}

// A 409 means the bucket already exists, which is the expected state after a
// restart, so it is not an error.
export async function ensureBucket(): Promise<void> {
  try {
    await client().send(new CreateBucketCommand({ Bucket: bucket() }));
  } catch (err) {
    if ((err as { $metadata?: { httpStatusCode?: number } }).$metadata?.httpStatusCode === 409) {
      return;
    }
    throw err;
  }
}

export async function putObject(key: string, body: Buffer, contentType?: string): Promise<void> {
  await client().send(
    new PutObjectCommand({ Bucket: bucket(), Key: key, Body: body, ContentType: contentType }),
  );
}

export async function getObject(key: string): Promise<Buffer> {
  const out = await client().send(new GetObjectCommand({ Bucket: bucket(), Key: key }));
  if (!out.Body) throw new Error(`object ${key} has no body`);
  return Buffer.from(await out.Body.transformToByteArray());
}

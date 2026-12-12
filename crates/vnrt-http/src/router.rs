//! The S3 path-style router (ADR-0005).
//!
//! A request path is `/{bucket}` or `/{bucket}/{key}`. The bucket and the key are
//! split on the first raw `/`, then each part is percent-decoded and validated
//! exactly once, here, at the boundary.

use http::Method;
use vnrt_core::{BucketName, ObjectKey};
use vnrt_s3::{S3Error, decode_path_segment};

/// Query parameters that select an S3 sub-resource or a different operation.
///
/// A request carrying any of them is not a plain object or bucket operation, so
/// it is refused as `NotImplemented` instead of being misread as one.
const SUBRESOURCES: &[&str] = &[
    "accelerate",
    "acl",
    "analytics",
    "attributes",
    "cors",
    "delete",
    "encryption",
    "intelligent-tiering",
    "inventory",
    "legal-hold",
    "lifecycle",
    "list-type",
    "location",
    "logging",
    "metrics",
    "notification",
    "object-lock",
    "ownershipControls",
    "partNumber",
    "policy",
    "policyStatus",
    "publicAccessBlock",
    "replication",
    "requestPayment",
    "restore",
    "retention",
    "select",
    "tagging",
    "torrent",
    "uploadId",
    "uploads",
    "versionId",
    "versioning",
    "versions",
    "website",
];

/// Header that turns a `PUT` into `CopyObject`.
const COPY_SOURCE: &str = "x-amz-copy-source";

/// An operation the service implements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `PUT /{bucket}`
    CreateBucket(BucketName),
    /// `DELETE /{bucket}`
    DeleteBucket(BucketName),
    /// `PUT /{bucket}/{key}`
    PutObject(BucketName, ObjectKey),
    /// `GET /{bucket}/{key}`
    GetObject(BucketName, ObjectKey),
    /// `HEAD /{bucket}/{key}`
    HeadObject(BucketName, ObjectKey),
    /// `DELETE /{bucket}/{key}`
    DeleteObject(BucketName, ObjectKey),
}

/// Resolves a request to a [`Route`].
///
/// Fails with `400` when the path does not decode or validate, and with
/// `501 NotImplemented` for every S3 operation this unit does not provide.
pub fn route<B>(request: &http::Request<B>) -> Result<Route, S3Error> {
    if request.headers().contains_key(COPY_SOURCE) || has_subresource(request.uri().query()) {
        return Err(S3Error::not_implemented());
    }

    let path = request.uri().path().strip_prefix('/').unwrap_or_default();
    if path.is_empty() {
        // `GET /` is ListBuckets.
        return Err(S3Error::not_implemented());
    }

    let (raw_bucket, raw_key) = path.split_once('/').unwrap_or((path, ""));
    let bucket = BucketName::parse(decode_path_segment(raw_bucket)?)
        .map_err(|error| S3Error::from_domain(&error))?;

    let method = request.method();
    if raw_key.is_empty() {
        return match *method {
            Method::PUT => Ok(Route::CreateBucket(bucket)),
            Method::DELETE => Ok(Route::DeleteBucket(bucket)),
            _ => Err(S3Error::not_implemented()),
        };
    }

    let key = ObjectKey::parse(decode_path_segment(raw_key)?)
        .map_err(|error| S3Error::from_domain(&error))?;
    match *method {
        Method::PUT => Ok(Route::PutObject(bucket, key)),
        Method::GET => Ok(Route::GetObject(bucket, key)),
        Method::HEAD => Ok(Route::HeadObject(bucket, key)),
        Method::DELETE => Ok(Route::DeleteObject(bucket, key)),
        _ => Err(S3Error::not_implemented()),
    }
}

/// Whether the query string names a sub-resource.
fn has_subresource(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        query
            .split('&')
            .map(|pair| pair.split_once('=').map_or(pair, |(name, _)| name))
            .any(|name| SUBRESOURCES.contains(&name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(method: Method, uri: &str) -> Result<Route, S3Error> {
        route(
            &http::Request::builder()
                .method(method)
                .uri(uri)
                .body(())
                .unwrap(),
        )
    }

    fn bucket(name: &str) -> BucketName {
        BucketName::parse(name).unwrap()
    }

    fn key(name: &str) -> ObjectKey {
        ObjectKey::parse(name).unwrap()
    }

    #[test]
    fn routes_bucket_operations() {
        assert_eq!(
            resolve(Method::PUT, "/photos").unwrap(),
            Route::CreateBucket(bucket("photos"))
        );
        assert_eq!(
            resolve(Method::DELETE, "/photos/").unwrap(),
            Route::DeleteBucket(bucket("photos"))
        );
    }

    #[test]
    fn routes_object_operations_with_nested_keys() {
        assert_eq!(
            resolve(Method::GET, "/photos/a/b%20c.jpg").unwrap(),
            Route::GetObject(bucket("photos"), key("a/b c.jpg"))
        );
        assert_eq!(
            resolve(Method::HEAD, "/photos/x").unwrap(),
            Route::HeadObject(bucket("photos"), key("x"))
        );
    }

    #[test]
    fn rejects_invalid_names() {
        assert_eq!(
            resolve(Method::PUT, "/BAD").unwrap_err().code(),
            "InvalidBucketName"
        );
        assert_eq!(
            resolve(Method::PUT, "/photos/%00").unwrap_err().code(),
            "InvalidArgument"
        );
    }

    #[test]
    fn refuses_unimplemented_operations() {
        for (method, uri) in [
            (Method::GET, "/"),
            (Method::GET, "/photos"),
            (Method::POST, "/photos/key"),
            (Method::GET, "/photos?list-type=2"),
            (Method::POST, "/photos/key?uploads"),
        ] {
            assert_eq!(
                resolve(method, uri).unwrap_err().code(),
                "NotImplemented",
                "{uri}"
            );
        }
    }

    #[test]
    fn ignores_unrelated_query_parameters() {
        assert_eq!(
            resolve(Method::GET, "/photos/key?response-content-type=text/plain").unwrap(),
            Route::GetObject(bucket("photos"), key("key"))
        );
    }
}

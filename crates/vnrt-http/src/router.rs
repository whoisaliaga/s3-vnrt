//! The S3 path-style router (ADR-0005).
//!
//! A request path is `/{bucket}` or `/{bucket}/{key}`. The bucket and the key are
//! split on the first raw `/`, then each part is percent-decoded and validated
//! exactly once, here, at the boundary.

use http::Method;
use vnrt_core::{BucketName, ObjectKey, VersionId};
use vnrt_s3::version::VERSION_ID_PARAM;
use vnrt_s3::{ListObjectsV2Request, S3Error, decode_path_segment, version_id_from_query};

/// Query parameters that select an S3 sub-resource or a different operation.
///
/// A request carrying any of them is not a plain object or bucket operation, so
/// it is refused as `NotImplemented` instead of being misread as one. The
/// exceptions are [`LIST_TYPE`] on `GET /{bucket}`, which selects
/// `ListObjectsV2`, and [`VERSION_ID_PARAM`] on `GET`, `HEAD` and `DELETE` of an
/// object, which names one version of it (ADR-0008). `versions`
/// (`ListObjectVersions`) is not implemented yet and stays `501`.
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

/// Query parameter that selects `ListObjectsV2` on `GET /{bucket}`.
const LIST_TYPE: &str = "list-type";

/// Header that turns a `PUT` into `CopyObject`.
const COPY_SOURCE: &str = "x-amz-copy-source";

/// An operation the service implements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `GET /`
    ListBuckets,
    /// `HEAD /{bucket}`
    HeadBucket(BucketName),
    /// `GET /{bucket}?list-type=2`
    ListObjectsV2(BucketName, ListObjectsV2Request),
    /// `PUT /{bucket}`
    CreateBucket(BucketName),
    /// `DELETE /{bucket}`
    DeleteBucket(BucketName),
    /// `PUT /{bucket}/{key}`
    PutObject(BucketName, ObjectKey),
    /// `GET /{bucket}/{key}`, of the current version or of `?versionId=`
    GetObject(BucketName, ObjectKey, Option<VersionId>),
    /// `HEAD /{bucket}/{key}`, of the current version or of `?versionId=`
    HeadObject(BucketName, ObjectKey, Option<VersionId>),
    /// `DELETE /{bucket}/{key}`: a delete marker, or with `?versionId=` the
    /// removal of exactly that version
    DeleteObject(BucketName, ObjectKey, Option<VersionId>),
}

/// Resolves a request to a [`Route`].
///
/// Fails with `400` when the path or a `versionId` does not decode or validate,
/// and with `501 NotImplemented` for every S3 operation this unit does not
/// provide.
/// `GET /{bucket}` is `ListObjectsV2` only with `list-type=2`; without it (V1),
/// or with `encoding-type` or `fetch-owner`, it is `501` as well.
pub fn route<B>(request: &http::Request<B>) -> Result<Route, S3Error> {
    let query = request.uri().query();
    if request.headers().contains_key(COPY_SOURCE)
        || query_names(query).any(|name| {
            name != LIST_TYPE && name != VERSION_ID_PARAM && SUBRESOURCES.contains(&name)
        })
    {
        return Err(S3Error::not_implemented());
    }
    let lists = query_names(query).any(|name| name == LIST_TYPE);
    let versioned = query_names(query).any(|name| name == VERSION_ID_PARAM);

    let method = request.method();
    let path = request.uri().path().strip_prefix('/').unwrap_or_default();
    if path.is_empty() {
        return match *method {
            Method::GET if !lists && !versioned => Ok(Route::ListBuckets),
            _ => Err(S3Error::not_implemented()),
        };
    }

    let (raw_bucket, raw_key) = path.split_once('/').unwrap_or((path, ""));
    let bucket = BucketName::parse(decode_path_segment(raw_bucket)?)
        .map_err(|error| S3Error::from_domain(&error))?;

    if raw_key.is_empty() {
        return match *method {
            _ if versioned => Err(S3Error::not_implemented()),
            Method::GET => ListObjectsV2Request::parse(query)
                .map(|listing| Route::ListObjectsV2(bucket, listing)),
            _ if lists => Err(S3Error::not_implemented()),
            Method::PUT => Ok(Route::CreateBucket(bucket)),
            Method::DELETE => Ok(Route::DeleteBucket(bucket)),
            Method::HEAD => Ok(Route::HeadBucket(bucket)),
            _ => Err(S3Error::not_implemented()),
        };
    }
    if lists {
        return Err(S3Error::not_implemented());
    }

    let key = ObjectKey::parse(decode_path_segment(raw_key)?)
        .map_err(|error| S3Error::from_domain(&error))?;
    match *method {
        Method::PUT if !versioned => Ok(Route::PutObject(bucket, key)),
        Method::GET => Ok(Route::GetObject(bucket, key, version_id_from_query(query)?)),
        Method::HEAD => Ok(Route::HeadObject(
            bucket,
            key,
            version_id_from_query(query)?,
        )),
        Method::DELETE => Ok(Route::DeleteObject(
            bucket,
            key,
            version_id_from_query(query)?,
        )),
        _ => Err(S3Error::not_implemented()),
    }
}

/// The raw parameter names of a query string.
fn query_names(query: Option<&str>) -> impl Iterator<Item = &str> {
    query
        .unwrap_or_default()
        .split('&')
        .map(|pair| pair.split_once('=').map_or(pair, |(name, _)| name))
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
            Route::GetObject(bucket("photos"), key("a/b c.jpg"), None)
        );
        assert_eq!(
            resolve(Method::HEAD, "/photos/x").unwrap(),
            Route::HeadObject(bucket("photos"), key("x"), None)
        );
    }

    #[test]
    fn routes_named_versions_of_objects() {
        let version = VersionId::generate();
        let query = format!("?versionId={version}");

        assert_eq!(
            resolve(Method::GET, &format!("/photos/x{query}")).unwrap(),
            Route::GetObject(bucket("photos"), key("x"), Some(version.clone()))
        );
        assert_eq!(
            resolve(Method::HEAD, &format!("/photos/x{query}")).unwrap(),
            Route::HeadObject(bucket("photos"), key("x"), Some(version.clone()))
        );
        assert_eq!(
            resolve(Method::DELETE, &format!("/photos/x{query}")).unwrap(),
            Route::DeleteObject(bucket("photos"), key("x"), Some(version.clone()))
        );
        assert_eq!(
            resolve(Method::DELETE, "/photos/x").unwrap(),
            Route::DeleteObject(bucket("photos"), key("x"), None)
        );
        assert_eq!(
            resolve(Method::GET, "/photos/x?versionId=bad")
                .unwrap_err()
                .code(),
            "InvalidArgument"
        );
        for (method, uri) in [
            (Method::PUT, format!("/photos/x{query}")),
            (Method::GET, format!("/photos{query}")),
            (Method::DELETE, format!("/photos{query}")),
            (Method::GET, format!("/{query}")),
            (Method::GET, "/photos?versions".to_owned()),
        ] {
            assert_eq!(
                resolve(method, &uri).unwrap_err().code(),
                "NotImplemented",
                "{uri}"
            );
        }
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
    fn routes_listing_operations() {
        assert_eq!(resolve(Method::GET, "/").unwrap(), Route::ListBuckets);
        assert_eq!(
            resolve(Method::HEAD, "/photos").unwrap(),
            Route::HeadBucket(bucket("photos"))
        );
        assert_eq!(
            resolve(Method::GET, "/photos?list-type=2&prefix=a%2F").unwrap(),
            Route::ListObjectsV2(
                bucket("photos"),
                ListObjectsV2Request::parse(Some("list-type=2&prefix=a/")).unwrap()
            )
        );
        assert_eq!(
            resolve(Method::GET, "/photos?list-type=2&continuation-token=!")
                .unwrap_err()
                .code(),
            "InvalidArgument"
        );
    }

    #[test]
    fn refuses_unimplemented_operations() {
        for (method, uri) in [
            (Method::GET, "/photos"),
            (Method::GET, "/photos?prefix=a"),
            (Method::GET, "/photos?list-type=1"),
            (Method::GET, "/photos?list-type=2&encoding-type=url"),
            (Method::GET, "/photos?list-type=2&fetch-owner=true"),
            (Method::GET, "/photos?list-type=2&acl"),
            (Method::GET, "/photos?versions"),
            (Method::GET, "/?list-type=2"),
            (Method::GET, "/?acl"),
            (Method::HEAD, "/"),
            (Method::PUT, "/photos?list-type=2"),
            (Method::HEAD, "/photos?list-type=2"),
            (Method::GET, "/photos/key?list-type=2"),
            (Method::POST, "/photos"),
            (Method::POST, "/photos/key"),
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
            Route::GetObject(bucket("photos"), key("key"), None)
        );
    }
}

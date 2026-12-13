//! Object versioning on the wire (ADR-0008).
//!
//! Every bucket is versioned. A request names a version with the `versionId`
//! query parameter; responses report the version they wrote or read in
//! [`VERSION_ID_HEADER`], and flag delete markers with [`DELETE_MARKER_HEADER`].

use vnrt_core::VersionId;

use crate::S3Error;
use crate::list::decode_query_component;

/// Query parameter naming one version of an object.
pub const VERSION_ID_PARAM: &str = "versionId";

/// Response header carrying the version a request wrote, read, or removed.
pub const VERSION_ID_HEADER: &str = "x-amz-version-id";

/// Response header set to `true` when the version involved is a delete marker.
pub const DELETE_MARKER_HEADER: &str = "x-amz-delete-marker";

/// Reads `versionId` from a query string.
///
/// Returns `None` without the parameter. A value this service could not have
/// minted, including an empty one, is `400 InvalidArgument`. The first
/// occurrence wins, as for every other parameter.
pub fn version_id_from_query(query: Option<&str>) -> Result<Option<VersionId>, S3Error> {
    for pair in query.unwrap_or_default().split('&') {
        let (raw_name, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode_query_component(raw_name)? != VERSION_ID_PARAM {
            continue;
        }
        let value = decode_query_component(raw_value)?;
        return VersionId::parse(value)
            .map(Some)
            .map_err(|error| S3Error::from_domain(&error));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_parameter_is_no_version() {
        assert_eq!(version_id_from_query(None).unwrap(), None);
        assert_eq!(
            version_id_from_query(Some("x-id=GetObject&versions")).unwrap(),
            None
        );
    }

    #[test]
    fn reads_minted_and_null_ids() {
        let minted = VersionId::generate();

        assert_eq!(
            version_id_from_query(Some(&format!("a=b&versionId={minted}&versionId=null"))).unwrap(),
            Some(minted)
        );
        assert_eq!(
            version_id_from_query(Some("versionId=null")).unwrap(),
            Some(VersionId::null())
        );
    }

    #[test]
    fn malformed_ids_are_invalid_argument() {
        for query in ["versionId", "versionId=", "versionId=abc", "versionId=%FF"] {
            let error = version_id_from_query(Some(query)).unwrap_err();
            assert_eq!(
                (error.status(), error.code()),
                (400, "InvalidArgument"),
                "{query}"
            );
        }
    }
}

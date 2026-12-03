//! AWS Signature Version 4 for the S3 API (header form), with ring's SHA-256 and HMAC. S3 rules:
//! the path is encoded once and never normalized; the query is sorted by encoded key and value.

use ring::{digest, hmac};

use crate::store::crypto::to_hex;

pub const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// SHA-256 of nothing, the payload hash of a request without a body.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub struct Creds<'a> {
    pub key_id: &'a str,
    pub secret: &'a str,
}

/// One request to sign. `path` is unencoded and starts with `/`; `query` holds unencoded pairs.
/// `headers` must include `host` and `x-amz-date`; every header given is signed.
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a [(String, String)],
    pub headers: &'a [(String, String)],
    pub payload_sha256: &'a str,
}

/// RFC 3986 unreserved characters pass; everything else is %XX in upper case.
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                o.push(b as char)
            }
            b'/' if keep_slash => o.push('/'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

pub fn canonical_query(query: &[(String, String)]) -> String {
    let mut q: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (uri_encode(k, false), uri_encode(v, false)))
        .collect();
    q.sort();
    q.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Lower-case names, values trimmed with inner runs of spaces collapsed, sorted by name.
fn canonical_headers(headers: &[(String, String)]) -> (String, String) {
    let mut h: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.trim().to_ascii_lowercase(),
                v.split_whitespace().collect::<Vec<_>>().join(" "),
            )
        })
        .collect();
    h.sort();
    let mut text = String::new();
    for (k, v) in &h {
        text.push_str(k);
        text.push(':');
        text.push_str(v);
        text.push('\n');
    }
    let signed = h
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    (text, signed)
}

/// The canonical request and the signed-headers list.
pub fn canonical_request(r: &Request) -> (String, String) {
    let (headers, signed) = canonical_headers(r.headers);
    (
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            r.method,
            uri_encode(r.path, true),
            canonical_query(r.query),
            headers,
            signed,
            r.payload_sha256
        ),
        signed,
    )
}

pub fn sha256_hex(b: &[u8]) -> String {
    to_hex(digest::digest(&digest::SHA256, b).as_ref())
}

fn hmac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), msg)
        .as_ref()
        .to_vec()
}

pub fn string_to_sign(amz_date: &str, scope: &str, canonical: &str) -> String {
    format!(
        "{ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    )
}

pub fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, service.as_bytes());
    hmac(&k, b"aws4_request")
}

/// The `Authorization` header value. The date comes from the request's `x-amz-date`.
pub fn authorization(
    c: &Creds,
    region: &str,
    service: &str,
    r: &Request,
) -> Result<String, String> {
    let amz_date = r
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-amz-date"))
        .map(|(_, v)| v.trim())
        .filter(|v| v.len() == 16)
        .ok_or("x-amz-date missing or malformed")?;
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let (canonical, signed) = canonical_request(r);
    let sts = string_to_sign(amz_date, &scope, &canonical);
    let sig = to_hex(&hmac(
        &signing_key(c.secret, date, region, service),
        sts.as_bytes(),
    ));
    Ok(format!(
        "{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}",
        c.key_id
    ))
}

/// `20261116T013000Z` from Unix seconds.
pub fn amz_date(t: u64) -> String {
    crate::util::rfc3339(t).replace(['-', ':'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    // AWS's published Signature Version 4 test suite (aws-sig-v4-test-suite), service
    // "service", region us-east-1, 2015-08-30T12:36:00Z.
    const SUITE: Creds = Creds {
        key_id: "AKIDEXAMPLE",
        secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
    };

    #[test]
    fn suite_get_vanilla() {
        let headers = h(&[
            ("Host", "example.amazonaws.com"),
            ("X-Amz-Date", "20150830T123600Z"),
        ]);
        let r = Request {
            method: "GET",
            path: "/",
            query: &[],
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
        };
        let (creq, _) = canonical_request(&r);
        assert_eq!(
            creq,
            "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            string_to_sign(
                "20150830T123600Z",
                "20150830/us-east-1/service/aws4_request",
                &creq
            ),
            "AWS4-HMAC-SHA256\n20150830T123600Z\n20150830/us-east-1/service/aws4_request\nbb579772317eb040ac9ed261061d46c1f17a8133879d6129b6e1c25292927e63"
        );
        assert_eq!(
            authorization(&SUITE, "us-east-1", "service", &r).unwrap(),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn suite_query_order_and_post() {
        let headers = h(&[
            ("Host", "example.amazonaws.com"),
            ("X-Amz-Date", "20150830T123600Z"),
        ]);
        let q = h(&[("Param2", "value2"), ("Param1", "value1")]);
        let r = Request {
            method: "GET",
            path: "/",
            query: &q,
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
        };
        assert!(
            authorization(&SUITE, "us-east-1", "service", &r)
                .unwrap()
                .ends_with(
                    "Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
                )
        );
        let r = Request {
            method: "POST",
            path: "/",
            query: &[],
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
        };
        assert!(
            authorization(&SUITE, "us-east-1", "service", &r)
                .unwrap()
                .ends_with(
                    "Signature=5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
                )
        );
    }

    // The S3 examples in AWS's "Signature Calculations for the Authorization Header" page:
    // bucket examplebucket, us-east-1, 2013-05-24T00:00:00Z.
    const S3: Creds = Creds {
        key_id: "AKIAIOSFODNN7EXAMPLE",
        secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    };

    fn s3_sig(
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        payload: &str,
    ) -> String {
        let mut headers = h(&[
            ("Host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-date", "20130524T000000Z"),
            ("x-amz-content-sha256", payload),
        ]);
        headers.extend(h(extra));
        let q = h(query);
        let r = Request {
            method,
            path,
            query: &q,
            headers: &headers,
            payload_sha256: payload,
        };
        authorization(&S3, "us-east-1", "s3", &r).unwrap()
    }

    #[test]
    fn s3_get_object_with_range() {
        assert_eq!(
            s3_sig(
                "GET",
                "/test.txt",
                &[],
                &[("Range", "bytes=0-9")],
                EMPTY_SHA256
            ),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn s3_put_object_encodes_the_path() {
        let body = "Welcome to Amazon S3.";
        let payload = sha256_hex(body.as_bytes());
        assert_eq!(
            payload,
            "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
        );
        assert!(
            s3_sig(
                "PUT",
                "/test$file.text",
                &[],
                &[
                    ("Date", "Fri, 24 May 2013 00:00:00 GMT"),
                    ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
                ],
                &payload
            )
            .ends_with("SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class, Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd")
        );
    }

    #[test]
    fn s3_bucket_subresource_and_list() {
        assert!(
            s3_sig("GET", "/", &[("lifecycle", "")], &[], EMPTY_SHA256).ends_with(
                "Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
            )
        );
        assert!(
            s3_sig(
                "GET",
                "/",
                &[("max-keys", "2"), ("prefix", "J")],
                &[],
                EMPTY_SHA256
            )
            .ends_with(
                "Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            )
        );
    }

    #[test]
    fn encoding() {
        assert_eq!(uri_encode("/a b/c~d$", true), "/a%20b/c~d%24");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
        assert_eq!(amz_date(1_794_706_200), "20261115T013000Z");
        assert_eq!(sha256_hex(b""), EMPTY_SHA256);
    }
}

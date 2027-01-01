use ag2_core::Error;
use ag2_http::Settings;
use aws_credential_types::{
    Credentials,
    provider::{ProvideCredentials, SharedCredentialsProvider},
};
use aws_sigv4::{
    http_request::{SignableBody, SignableRequest, SigningSettings, sign},
    sign::v4,
};
use reqwest::{
    RequestBuilder,
    header::{HeaderName, HeaderValue},
};
use std::time::SystemTime;

pub(super) async fn authorize(
    builder: RequestBuilder,
    config: &Settings,
    region: &str,
    source: Option<&SharedCredentialsProvider>,
) -> Result<RequestBuilder, Error> {
    let credentials = if let Some(source) = source {
        source
            .provide_credentials()
            .await
            .map_err(|_| config.error("AWS credential provider failed"))?
    } else if let Some(key) = config.key(&["AWS_BEARER_TOKEN_BEDROCK"]) {
        return Ok(builder.bearer_auth(key));
    } else {
        let required = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| config.error("provide a Bedrock API key or AWS credentials"))
        };
        Credentials::new(
            required("AWS_ACCESS_KEY_ID")?,
            required("AWS_SECRET_ACCESS_KEY")?,
            std::env::var("AWS_SESSION_TOKEN").ok(),
            None,
            "environment",
        )
    };
    let failed = || config.error("could not sign Bedrock request");
    let (client, request) = builder.build_split();
    let mut request = request.map_err(|_| failed())?;
    let identity = credentials.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("bedrock")
        .time(SystemTime::now())
        .settings(SigningSettings::default())
        .build()
        .map_err(|_| failed())?
        .into();
    let payload = request
        .body()
        .and_then(|b| b.as_bytes())
        .ok_or_else(failed)?;
    let headers = request
        .headers()
        .iter()
        .map(|(key, value)| Ok((key.as_str(), value.to_str().map_err(|_| failed())?)))
        .collect::<Result<Vec<_>, Error>>()?;
    let signable = SignableRequest::new(
        request.method().as_str(),
        request.url().as_str(),
        headers.into_iter(),
        SignableBody::Bytes(payload),
    )
    .map_err(|_| failed())?;
    let (instructions, _) = sign(signable, &params).map_err(|_| failed())?.into_parts();
    for (name, value) in instructions.headers() {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| failed())?;
        let mut value = HeaderValue::from_str(value).map_err(|_| failed())?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    Ok(RequestBuilder::from_parts(client, request))
}

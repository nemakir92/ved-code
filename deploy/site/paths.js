// CloudFront viewer-request function: the docs use folder URLs (/docs/aws/), stored in the
// bucket as /docs/aws/index.html. Also sends /docs/aws to /docs/aws/ so relative links work.
function handler(event) {
  var request = event.request;
  var uri = request.uri;
  if (uri.endsWith("/")) {
    request.uri = uri + "index.html";
    return request;
  }
  var last = uri.substring(uri.lastIndexOf("/") + 1);
  if (last.indexOf(".") === -1) {
    var qs = [];
    var q = request.querystring;
    for (var k in q) {
      if (q[k].multiValue) {
        q[k].multiValue.forEach(function (v) { qs.push(k + "=" + v.value); });
      } else {
        qs.push(k + "=" + q[k].value);
      }
    }
    return {
      statusCode: 301,
      statusDescription: "Moved Permanently",
      headers: { location: { value: uri + "/" + (qs.length ? "?" + qs.join("&") : "") } },
    };
  }
  return request;
}

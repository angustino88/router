Test-only RSA key and self-signed certificate for the client-assertion tests in src/jobs/credentials.rs.
Never trusted anywhere; regenerate with:
  openssl req -x509 -newkey rsa:2048 -nodes -keyout test-client.key -out test-client.crt -days 36500 -subj "/CN=labmango-router-test-only"
  openssl rsa -in test-client.key -traditional -out test-client.key && openssl rsa -in test-client.key -pubout -out test-client.pub.pem

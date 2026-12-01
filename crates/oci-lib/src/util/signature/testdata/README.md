# RSA interoperability vectors

Test-only keys and signatures produced by OpenSSL 4.1.0, so the RSA paths are
checked against an independent implementation. The keys protect nothing.

For each size (2048/sha256/32, 3072/sha384/48, 4096/sha512/64):

```sh
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:$bits -outform DER -out rsa$bits.pkcs8.der
# Self-signed, PKCS#1 v1.5 certificate signature.
openssl req -new -x509 -key rsa$bits.pkcs8.der -keyform DER -$md -days 36500 \
  -subj "/CN=oci-lib test rsa$bits" -outform DER -out rsa$bits.cert.der
# RSASSA-PSS over message.txt, MGF1 with the same hash, salt length = hash length.
openssl dgst -$md -sign rsa$bits.pkcs8.der -keyform DER -sigopt rsa_padding_mode:pss \
  -sigopt rsa_pss_saltlen:$salt -sigopt rsa_mgf1_md:$md -out rsa$bits.pss.sig message.txt
```

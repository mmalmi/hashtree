from pathlib import Path
import base64,hashlib,io,json,re,subprocess,tarfile,urllib.request
root=Path.cwd()
lock=(root/'pnpm-lock.yaml').read_text()
items=re.findall(r'resolution: \{integrity: (sha512-[A-Za-z0-9+/=]+), tarball: (https://github.com/[^}, ]+)\}',lock)
assert len(items)==lock.count('tarball: https://github.com/') and items
records=[]
for sri,url in items:
    with urllib.request.urlopen(url,timeout=60) as response:
        data=response.read()
    assert sri=='sha512-'+base64.b64encode(hashlib.sha512(data).digest()).decode(),url
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        manifest=json.load(archive.extractfile('package/package.json'))
        name=manifest['name']
        target=Path('/stage/expected')/name
        archive.extractall(target,filter='data')
    ref=target/'package'
    if name=='@fips/transport-webrtc':
        subprocess.run(['git','apply','--unsafe-paths',str(root/'patches/fips-transport-webrtc-bounded-replay.patch')],cwd=ref,check=True)
    candidates={p.resolve().parent for p in (root/'node_modules/.pnpm').glob('*/node_modules/'+name+'/package.json') if json.loads(p.read_bytes())['version']==manifest['version']}
    assert candidates,name
    files=[f for f in ref.rglob('*') if f.is_file()]
    for installed in candidates:
        for f in files:
            actual=installed/f.relative_to(ref)
            assert f.read_bytes()==actual.read_bytes() and (f.stat().st_mode&0o111)==(actual.stat().st_mode&0o111),(name,f)
    records.append(dict(package=name,version=manifest['version'],sha256=hashlib.sha256(data).hexdigest(),integrity=sri,files=len(files)))
Path('/stage/evidence/installed-archives.json').write_text(json.dumps(records,indent=2))

"""Real qpdf cross-surface qualification. Requires built anpdf, qpdf 12.4.2, Poppler."""
import argparse,fcntl,hashlib,importlib.util,io,json,os,pathlib,pty,select,shutil,signal,socket,struct,subprocess,sys,tempfile,termios,time,urllib.request,urllib.error,zlib
from PIL import Image
from pypdf import PdfReader, PdfWriter
from pypdf.annotations import Text, Link
from pypdf.generic import DecodedStreamObject, NameObject
ROOT=pathlib.Path(__file__).resolve().parents[1]
BIN=pathlib.Path(os.environ.get('ANPDF_BINARY',ROOT/'target/debug/anpdf')).resolve()
QPDF=pathlib.Path(os.environ.get('ANPDF_QPDF') or shutil.which('qpdf') or '/usr/bin/qpdf').resolve()
PDFOXIDE=os.environ.get('ANPDF_EXPECT_PDFOXIDE')=='1'
spec=importlib.util.spec_from_file_location('fixtures',ROOT/'fixtures/generate.py');gen=importlib.util.module_from_spec(spec);spec.loader.exec_module(gen)

def digest(path):return hashlib.sha256(path.read_bytes()).hexdigest()
def progress(message):
    if os.environ.get('ANPDF_TEST_PROGRESS'):print(message,file=sys.stderr,flush=True)
def mcp_send(p,v):p.stdin.write(json.dumps(v)+'\n');p.stdin.flush()
def mcp_read(p):
    line=p.stdout.readline();assert line,'MCP closed unexpectedly';return json.loads(line)

def check_mcp_destination_guard(root):
    root.mkdir()
    traced=root/'traced.pdf';traced.write_bytes(gen.traced_pdf(2))
    small=root/'small.pdf';small.write_bytes(gen.pdf(['ALLOWED']))
    before={p.name:digest(p) for p in root.iterdir()}
    with subprocess.Popen([str(BIN),'mcp','--root',str(root),'--qpdf',str(QPDF),
                           '--output-only','compact.pdf','--output-byte-ceiling','50000','--output-operation','compressPdf'],
                          stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True) as p:
        next_id=0
        def ask(method,params):
            nonlocal next_id
            next_id+=1
            mcp_send(p,{'jsonrpc':'2.0','id':next_id,'method':method,'params':params})
            response=mcp_read(p)
            assert response.get('id')==next_id and 'result' in response,response
            return response['result']
        def call(name,arguments,error=None):
            response=ask('tools/call',{'name':name,'arguments':arguments})
            assert response['isError']==bool(error),response
            if error:assert json.loads(response['content'][0]['text'])['error']['code']==error,response
            return response
        try:
            ask('initialize',{'protocolVersion':'2025-11-25','clientInfo':{'name':'test','version':'1'},'capabilities':{}})
            mcp_send(p,{'jsonrpc':'2.0','method':'notifications/initialized'})
            tools={t['name']:t for t in ask('tools/list',{})['tools']}
            assert set(tools)=={'inspectPdf','extractText','compressPdf'},tools.keys()
            desc=tools['compressPdf']['description']
            assert 'compact.pdf' in desc and '50000 bytes' in desc,desc
            request={'input':{'path':'traced.pdf'},'mode':'lossless','output':{'path':'compact.pdf'}}
            call('inspectPdf',{'input':request['input']})
            call('compressPdf',dict(request,output={'path':'probe.pdf'}),'ACCESS_DENIED')
            call('extractPdf',{'input':request['input'],'pages':[1],'output':request['output']},'ACCESS_DENIED')
            call('reorderPages',{'input':request['input'],'pages':[2,1],'output':request['output']},'ACCESS_DENIED')
            call('splitPdf',{'input':request['input'],'parts':[
                {'pages':[1],'output':request['output']},{'pages':[2],'output':{'path':'probe.pdf'}}]},'ACCESS_DENIED')
            miss=call('compressPdf',dict(request,maxOutputBytes=50000,onTargetMiss='error'),'SIZE_TARGET_UNMET')
            error=json.loads(miss['content'][0]['text'])['error']
            assert error['retryable'] is False and '50000-byte limit' in error['message'],error
            assert 'no output was published' in error['message'] and 'Retry only if the caller authorizes' in error['message'],error
            call('compressPdf',dict(request,maxOutputBytes=50000,onTargetMiss='bestEffort'),'LIMIT_EXCEEDED')
            call('compressPdf',request,'LIMIT_EXCEEDED')
            assert {f.name:digest(f) for f in root.iterdir()}==before
            call('compressPdf',dict(request,input={'path':'small.pdf'}))
            output=root/'compact.pdf';after=digest(output)
            assert output.stat().st_size<=50000 and subprocess.check_output(['pdftotext',output,'-']).strip()==b'ALLOWED'
            call('compressPdf',dict(request,output={'path':'compact.pdf','replaceExisting':True}),'ACCESS_DENIED')
            assert {f.name:digest(f) for f in root.iterdir()}==dict(before,**{'compact.pdf':after})
        finally:
            p.stdin.close();assert p.wait(timeout=10)==0 and not p.stderr.read()

def http(port,token,path,data=None,extra=None,timeout=15):
    headers={'Authorization':'Bearer '+token};headers.update(extra or {})
    if data is not None:headers['Content-Type']='application/json'
    r=urllib.request.Request(f'http://127.0.0.1:{port}'+path,data=None if data is None else json.dumps(data).encode(),headers=headers)
    try:
        with urllib.request.urlopen(r,timeout=timeout) as r:return r.status,json.load(r)
    except urllib.error.HTTPError as e:return e.code,json.load(e)

def write_delayed_qpdf(path,real,log,delay=1.0):
    script=f'''#!/usr/bin/python3
import json,os,sys,time
with open({str(log)!r},'a') as f:f.write(json.dumps({{'pid':os.getpid(),'args':sys.argv[1:]}})+'\\n')
time.sleep({float(delay)!r})
os.execv({str(real)!r},[{str(real)!r}]+sys.argv[1:])
'''
    path.write_text(script)
    path.chmod(0o700)

def wait_qpdf_log(log,timeout=10):
    deadline=time.time()+timeout
    while time.time()<deadline:
        if log.exists():
            rows=[json.loads(line) for line in log.read_text().splitlines() if line.strip()]
            work=[row for row in rows if row.get('args')!=['--version']]
            if work:return work
        time.sleep(.02)
    raise AssertionError('delayed qpdf wrapper did not start')

def pid_alive(pid):
    try:os.kill(pid,0);return True
    except (ProcessLookupError,PermissionError):return False

def race_cli(root,bin,qpdf,request,mutate,expected):
    before=digest(root/request['input']['path'])
    proc=subprocess.Popen([str(bin),'extract','--root',str(root),'--qpdf',str(qpdf),'--request-json',json.dumps(request)],stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    wait_qpdf_log(root/'qpdf-log.jsonl')
    mutate()
    out,err=proc.communicate(timeout=15)
    error=json.loads(err)['error']
    assert not out and error['code']==expected,(proc.returncode,out,err)
    assert digest(root/request['input']['path'])!=before or expected!='INPUT_CHANGED'
    return error

def build_pdf(objs, trailer_extra=b''):
    res=bytearray(b'%PDF-1.7\n');offs=[0]
    for i,o in enumerate(objs,1):offs.append(len(res));res.extend(f'{i} 0 obj\n'.encode()+o+b'\nendobj\n')
    xref=len(res);res.extend(f'xref\n0 {len(objs)+1}\n0000000000 65535 f \n'.encode())
    for o in offs[1:]:res.extend(f'{o:010d} 00000 n \n'.encode())
    res.extend(b'trailer\n<< /Size '+str(len(objs)+1).encode()+b' /Root 1 0 R'+trailer_extra+b' >>\nstartxref\n'+str(xref).encode()+b'\n%%EOF\n');return bytes(res)

def scan_only_fixture():
    raw=zlib.compress(bytes([120,140,160]*256))
    paint=b'q 300 0 0 200 0 0 cm /Im1 Do Q'
    return build_pdf([
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /XObject << /Im1 4 0 R >> >> /Contents 5 0 R >>',
        b'<< /Type /XObject /Subtype /Image /Width 16 /Height 16 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length '+str(len(raw)).encode()+b' >>\nstream\n'+raw+b'\nendstream',
        b'<< /Length '+str(len(paint)).encode()+b' >>\nstream\n'+paint+b'\nendstream',
    ])

def outline_rich_fixture():
    s1=b'BT /F1 18 Tf 40 120 Td (LOCKED-PAGE-ONE) Tj ET'
    s2=b'BT /F1 18 Tf 40 120 Td (OUTLINE-PAGE-TWO) Tj ET'
    s3=b'BT /F1 18 Tf 40 120 Td (OUTLINE-PAGE-THREE) Tj ET'
    font=b'/Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>'
    return build_pdf([
        b'<< /Type /Catalog /Pages 2 0 R /Outlines 9 0 R >>',
        b'<< /Type /Pages /Count 3 /Kids [3 0 R 5 0 R 7 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] '+font+b' /Contents 4 0 R >>',
        b'<< /Length '+str(len(s1)).encode()+b' >>\nstream\n'+s1+b'\nendstream',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] '+font+b' /Contents 6 0 R >>',
        b'<< /Length '+str(len(s2)).encode()+b' >>\nstream\n'+s2+b'\nendstream',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] '+font+b' /Contents 8 0 R >>',
        b'<< /Length '+str(len(s3)).encode()+b' >>\nstream\n'+s3+b'\nendstream',
        b'<< /Type /Outlines /First 10 0 R /Last 13 0 R /Count 4 >>',
        b'<< /Title (Chapter 1) /Parent 9 0 R /Next 12 0 R /First 11 0 R /Last 11 0 R /Count 1 /Dest [3 0 R /Fit] >>',
        b'<< /Title (Section 1.1) /Parent 10 0 R /Dest [5 0 R /Fit] >>',
        b'<< /Title (Chapter 2) /Parent 9 0 R /Prev 10 0 R /Next 13 0 R /Dest [7 0 R /Fit] >>',
        b'<< /Title (External Annex) /Parent 9 0 R /Prev 12 0 R /A << /S /URI /URI (https://example.invalid/annex) >> >>',
        b'<< /Title (Outline Contract) /Author (Synthetic Author) /Subject (AX Transparency) /Keywords (ax, outline, metadata) /Creator (Synthetic Creator) /Producer (Synthetic Producer) /CreationDate (D:20260102030405Z) /ModDate (D:20260103040506Z) >>',
    ], trailer_extra=b' /Info 14 0 R')

def outline_huge_fixture(count=1005):
    objs=[
        b'<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 4 0 R >>',
        b'<< /Length 0 >>\nstream\n\nendstream',
        f'<< /Type /Outlines /First 6 0 R /Last {5+count} 0 R /Count {count} >>'.encode(),
    ]
    for k in range(1,count+1):
        oid=5+k
        prev_part=f' /Prev {oid-1} 0 R' if k>1 else ''
        next_part=f' /Next {oid+1} 0 R' if k<count else ''
        objs.append(f'<< /Title (Item {k}) /Parent 5 0 R{prev_part}{next_part} /Dest [3 0 R /Fit] >>'.encode())
    return build_pdf(objs)

def outline_deep_fixture(depth=140):
    objs=[
        b'<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 4 0 R >>',
        b'<< /Length 0 >>\nstream\n\nendstream',
        b'<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 140 >>',
    ]
    for d in range(depth):
        oid=6+d
        parent=5 if d==0 else oid-1
        child=f' /First {oid+1} 0 R /Last {oid+1} 0 R /Count 1' if d+1<depth else ''
        objs.append(f'<< /Title (Depth {d+1}) /Parent {parent} 0 R{child} /Dest [3 0 R /Fit] >>'.encode())
    return build_pdf(objs)

def annot_vs_form_fixture():
    body=b'BT /F1 14 Tf 20 160 Td (CONTRACT-BODY) Tj ET'
    red_ap=b'1 0 0 rg 0 0 80 80 re f\n'
    blue_ap=b'0 0 1 rg 0 0 80 80 re f\n'
    return build_pdf([
        b'<< /Type /Catalog /Pages 2 0 R /AcroForm 9 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> /Contents 4 0 R /Annots [5 0 R 7 0 R] >>',
        b'<< /Length '+str(len(body)).encode()+b' >>\nstream\n'+body+b'\nendstream',
        b'<< /Type /Annot /Subtype /Square /Rect [20 30 100 110] /F 4 /AP << /N 6 0 R >> >>',
        b'<< /Type /XObject /Subtype /Form /BBox [0 0 80 80] /Resources << >> /Length '+str(len(red_ap)).encode()+b' >>\nstream\n'+red_ap+b'\nendstream',
        b'<< /Type /Annot /Subtype /Widget /FT /Tx /T (sig_field) /Rect [180 30 260 110] /F 4 /AP << /N 8 0 R >> >>',
        b'<< /Type /XObject /Subtype /Form /BBox [0 0 80 80] /Resources << >> /Length '+str(len(blue_ap)).encode()+b' >>\nstream\n'+blue_ap+b'\nendstream',
        b'<< /Fields [7 0 R] >>',
    ])

def render_fixture(annotations=False, oversized=False, paint=True, page_entries=b''):
    box=b'/MediaBox [0 0 9000 100]' if oversized else b'/MediaBox [0 0 300 200] /CropBox [20 30 170 110] /Rotate 90'
    annots=b' /Annots [5 0 R]' if annotations else b''
    content=b'1 0 0 rg 40 40 50 30 re f' if paint else b''
    objs=[
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R '+box+annots+page_entries+b' /Resources << >> /Contents 4 0 R >>',
        b'<< /Length '+str(len(content)).encode()+b' >>\nstream\n'+content+b'\nendstream',
    ]
    if annotations:
        appearance=b'0 0 1 rg 0 0 45 45 re f'
        objs.extend([
            b'<< /Type /Annot /Subtype /Square /Rect [90 50 135 95] /F 4 /AP << /N 6 0 R >> >>',
            b'<< /Type /XObject /Subtype /Form /BBox [0 0 45 45] /Resources << >> /Length '
            +str(len(appearance)).encode()+b' >>\nstream\n'+appearance+b'\nendstream',
        ])
    return build_pdf(objs)

def check_license_regeneration(root):
    root.mkdir()
    for name in ('build/licenses.py','build/get-pdfium.py','build.rs','Cargo.toml','Cargo.lock','src/main.rs','src/lib.rs'):
        dest=root/name;dest.parent.mkdir(parents=True,exist_ok=True);shutil.copyfile(ROOT/name,dest)
    shutil.copytree(ROOT/'THIRD_PARTY_LICENSES',root/'THIRD_PARTY_LICENSES')
    pdfium=ROOT/'build/work/pdfium'
    if pdfium.is_dir():
        target=root/'build/work/pdfium';shutil.copytree(pdfium/'licenses',target/'licenses')
        for name in ('LICENSE','VERSION'):shutil.copyfile(pdfium/name,target/name)
    else:
        subprocess.run([sys.executable,str(root/'build/get-pdfium.py'),str(root/'build/work/pdfium')],check=True)
    command=[sys.executable,str(root/'build/licenses.py')]
    subprocess.run(command,check=True)
    subprocess.run([*command,'--check'],check=True)
    subprocess.run([*command,'--check','--features','pdfoxide'],check=True)
    assert (root/'license-manifest.json').read_bytes()==(ROOT/'license-manifest.json').read_bytes()

def rich_pdf(path,title):
    w=PdfWriter()
    for _ in range(3):w.add_blank_page(width=300,height=200)
    w.add_metadata({'/Title':title,'/Author':'Synthetic','/Custom':'Synthetic custom metadata'})
    xmp=DecodedStreamObject();xmp.set_data(b'<?xpacket begin=""?><synthetic>metadata</synthetic><?xpacket end="w"?>')
    xmp[NameObject('/Type')]=NameObject('/Metadata');xmp[NameObject('/Subtype')]=NameObject('/XML')
    w.root_object[NameObject('/Metadata')]=w._add_object(xmp)
    w.add_outline_item('First page',0);w.add_outline_item('Last page',2)
    w.add_attachment('sample.txt',b'Synthetic attachment')
    w.add_annotation(0,Text(rect=(10,10,30,30),text='Synthetic note'))
    w.add_annotation(2,Link(rect=(10,10,30,30),url='https://example.invalid/'))
    with path.open('wb') as f:w.write(f)

def qpdf_features(path):
    v=json.loads(subprocess.check_output([str(QPDF),'--json=2','--json-stream-data=none',str(path)]));objs=v['qpdf'][1]
    def resolve(value):return objs['obj:'+value]['value'] if isinstance(value,str) else value
    trailer=objs['trailer']['value'];catalog=resolve(trailer['/Root'])
    xmp=catalog.get('/Metadata')
    if xmp:xmp=subprocess.check_output([str(QPDF),'--show-object='+xmp.removesuffix(' R').replace(' ',','),'--filtered-stream-data',str(path)])
    attachments={key:subprocess.check_output([str(QPDF),'--show-attachment='+key,str(path)]) for key in v['attachments']}
    annots=[len(resolve(resolve(page['object']).get('/Annots',[]))) for page in v['pages']]
    return {'metadata':resolve(trailer.get('/Info',{})),'xmp':xmp,'outlines':[(o['title'],o['destpageposfrom1']) for o in v['outlines']],'attachments':attachments,'annotations':annots}

def run(routine=False):
 with tempfile.TemporaryDirectory(prefix='anpdf-tests-') as t:
    base=pathlib.Path(t);roots={s:base/s for s in ['cli','http','mcp']}
    check_mcp_destination_guard(base/'mcp-guard')
    if PDFOXIDE:check_license_regeneration(base/'license-inventory')
    # Fine outlined rules, a dark anchor, and a separate color patch. Split
    # each rule into uneven collinear segments to exercise dense path input.
    rules=['0.8 G 0.55 w']
    for row in range(24):
        y=230-row*8
        rules.append(f'22 {y} m '+' '.join(f'{22+i/3+((i*37+row*23)%97)/1000:.3f} {y} l' for i in range(1,300))+' S')
    rules.append('0 g 24 257 40 4 re f .15 .4 .85 rg 167 201 34 38 re f')
    rules.append('0.95 G 1 w 24 18 m 195 18 l S 1 .85 .8 rg 210 21 1 .3 re f')
    layered_fixture=gen.mixed_page_pdf('\n'.join(rules).encode())
    geometry_objects=[b'<< /Type /Catalog /Pages 2 0 R >>',b'<< /Type /Pages /Count 3 /Kids [3 0 R 5 0 R 7 0 R] >>']
    for box,rotation,x,y in [('[500 600 800 800]',0,540,720),('[0 0 300 200]',90,240,120),('[0 0 300 200]',270,240,120)]:
        stream=f'BT /F1 12 Tf {x} {y} Td (PAGE-A) Tj ET'.encode();number=len(geometry_objects)+1
        geometry_objects.append(f'<< /Type /Page /Parent 2 0 R /MediaBox {box} /CropBox {box} /Rotate {rotation} /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> /Contents {number+1} 0 R >>'.encode())
        geometry_objects.append(b'<< /Length '+str(len(stream)).encode()+b' >>\nstream\n'+stream+b'\nendstream')
    bomb_data=b' '*(40*1024*1024)
    for _ in range(3):bomb_data=zlib.compress(bomb_data,9)
    bomb_pdf=build_pdf([
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 4 0 R >>',
        b'<< /Filter [/FlateDecode /FlateDecode /FlateDecode] /Length '+str(len(bomb_data)).encode()+b' >>\nstream\n'+bomb_data+b'\nendstream',
    ])
    bad_filter_pdf=build_pdf([
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
        b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 4 0 R >>',
        b'<< /Filter /UnknownDecode /Length 4 >>\nstream\nabcd\nendstream',
    ])
    cyclic_pdf=build_pdf([
        b'<< /Type /Catalog /Pages 2 0 R >>',
        b'<< /Type /Pages /Count 1 /Kids [2 0 R] /Parent 2 0 R >>',
    ])
    scan_only_pdf=scan_only_fixture()
    outline_rich_pdf=outline_rich_fixture()
    outline_huge_pdf=outline_huge_fixture()
    outline_deep_pdf=outline_deep_fixture()
    annot_vs_form_pdf=annot_vs_form_fixture()
    (base/'outline-rich-src.pdf').write_bytes(outline_rich_pdf)
    subprocess.run([str(QPDF),'--encrypt','read-user-secret','read-owner-secret','256','--',str(base/'outline-rich-src.pdf'),str(base/'locked-read-src.pdf')],check=True,capture_output=True)
    for root in roots.values():
        gen.generate(root)
        (root/'scan-only.pdf').write_bytes(scan_only_pdf)
        (root/'outline-rich.pdf').write_bytes(outline_rich_pdf)
        (root/'outline-huge.pdf').write_bytes(outline_huge_pdf)
        (root/'outline-deep.pdf').write_bytes(outline_deep_pdf)
        (root/'annot-vs-form.pdf').write_bytes(annot_vs_form_pdf)
        shutil.copyfile(base/'locked-read-src.pdf',root/'locked-read.pdf')
        (root/'traced-rotated.pdf').write_bytes(gen.traced_pdf(1,parent_entries='/Rotate 90'))
        (root/'layered-fixture.pdf').write_bytes(layered_fixture)
        (root/'traced-cropped.pdf').write_bytes(gen.traced_pdf(1,parent_entries='/CropBox [0 0 160 270]'))
        (root/'render-geometry.pdf').write_bytes(render_fixture())
        if PDFOXIDE:
            (root/'crop.pdf').write_bytes(render_fixture())
            (root/'annotation.pdf').write_bytes(render_fixture(annotations=True))
            (root/'oxide-blank.pdf').write_bytes(render_fixture(paint=False))
            (root/'oversized.pdf').write_bytes(render_fixture(oversized=True))
            (root/'custom-unit.pdf').write_bytes(render_fixture(page_entries=b' /UserUnit 2.5'))
            (root/'default-unit.pdf').write_bytes(render_fixture(page_entries=b' /UserUnit 1'))
            (root/'null-unit.pdf').write_bytes(render_fixture(page_entries=b' /UserUnit null'))
        rich_pdf(root/'primary.pdf','Primary');rich_pdf(root/'secondary.pdf','Secondary')
        large=PdfWriter();large.add_blank_page(width=300,height=200)
        large.add_attachment('large.txt',b'x'*(33*1024*1024))
        with (root/'large-attachment.pdf').open('wb') as f:large.write(f)
        (root/'text-geometry.pdf').write_bytes(build_pdf(geometry_objects))
        (root/'blank.pdf').write_bytes(gen.pdf(['']))
        (root/'annotated.pdf').write_bytes(build_pdf([
            b'<< /Type /Catalog /Pages 2 0 R /AcroForm 7 0 R >>',
            b'<< /Type /Pages /Count 1 /Kids [3 0 R] >>',
            b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 4 0 R /Annots [5 0 R 6 0 R] >>',
            b'<< /Length 0 >>\nstream\n\nendstream',
            b'<< /Type /Annot /Subtype /Square /Rect [0 0 300 200] /F 4 /AP << /N 8 0 R >> >>',
            b'<< /Type /Annot /Subtype /Widget /FT /Tx /T (synthetic) /Rect [0 0 300 200] /F 4 /AP << /N 8 0 R >> >>',
            b'<< /Fields [6 0 R] >>',
            b'<< /Type /XObject /Subtype /Form /BBox [0 0 300 200] /Resources << >> /Length 26 >>\nstream\n1 0 0 rg 0 0 300 200 re f\n\nendstream',
        ]))
        (root/'huge.pdf').write_bytes(gen.pdf(['HUGE']).replace(b'300 200',b'9000 9000'))
        if os.environ.get('ANPDF_TEST_FONT'):
            from fontTools.ttLib import TTFont
            from fontTools.varLib.instancer import instantiateVariableFont
            from fontTools import subset
            from reportlab.pdfbase import pdfmetrics
            from reportlab.pdfbase.ttfonts import TTFont as RLFont
            from reportlab.pdfgen import canvas
            font=instantiateVariableFont(TTFont(os.environ['ANPDF_TEST_FONT']),{'wght':400},inplace=True)
            sub=subset.Subsetter();sub.populate(text='中文页面测试 ABC 123');sub.subset(font);font.save(root/'test-font.ttf')
            pdfmetrics.registerFont(RLFont('SyntheticCJK',str(root/'test-font.ttf')))
            c=canvas.Canvas(str(root/'provider-cjk.pdf'),pagesize=(360,180),invariant=1);c.setAuthor('');c.setFont('SyntheticCJK',24);c.drawString(24,90,'中文页面测试 ABC 123');c.showPage();c.save()
        subprocess.run([str(QPDF),'--encrypt','','synthetic-only','256','--',str(root/'one.pdf'),str(root/'encrypted.pdf')],check=True,capture_output=True)
        (root/'truncated.pdf').write_bytes(b'%PDF-1.7\n1 0 obj\n<< /Type /Catalog')
        (root/'bad-header.pdf').write_bytes(b'NOT-A-PDF-HEADER\x00\xff')
        (root/'bad-filter.pdf').write_bytes(bad_filter_pdf)
        (root/'cyclic.pdf').write_bytes(cyclic_pdf)
        (root/'flate-bomb.pdf').write_bytes(bomb_pdf)
        if os.environ.get('ANPDF_EDGE_FIXTURES'):
            for name in ['chinese.pdf','signed.pdf','tampered.pdf']:shutil.copyfile(pathlib.Path(os.environ['ANPDF_EDGE_FIXTURES'])/name,root/name)
        (root/'alias.pdf').hardlink_to(root/'one.pdf');(root/'symlink.pdf').symlink_to('one.pdf')
    token='synthetic-loopback-test-credential-only';token_file=base/'http-credential';token_file.write_text(token);token_file.chmod(0o600)
    with socket.socket() as s:s.bind(('127.0.0.1',0));port=s.getsockname()[1]
    server=subprocess.Popen([str(BIN),'serve','--root',str(roots['http']),'--qpdf',str(QPDF),'--port',str(port),'--token-file',str(token_file)],stdout=subprocess.PIPE,stderr=subprocess.PIPE)
    mcp=subprocess.Popen([str(BIN),'mcp','--root',str(roots['mcp']),'--qpdf',str(QPDF)],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        for _ in range(100):
            try:
                status,discovery=http(port,token,'/v1/operations');assert status==200;break
            except (OSError,urllib.error.URLError):time.sleep(.05)
        else:raise AssertionError('HTTP did not start')
        mcp_send(mcp,{'jsonrpc':'2.0','id':1,'method':'initialize','params':{'protocolVersion':'2025-11-25','capabilities':{},'clientInfo':{'name':'synthetic-test','version':'1'}}});assert mcp_read(mcp)['result']['protocolVersion']=='2025-11-25'
        mcp_send(mcp,{'jsonrpc':'2.0','method':'notifications/initialized'})
        mcp_send(mcp,{'jsonrpc':'2.0','id':2,'method':'tools/list'});tools=mcp_read(mcp)['result']['tools']
        assert {t['name'] for t in tools}=={o['operationId'] for o in discovery['operations']}
        for tool in tools:
            op=next(o for o in discovery['operations'] if o['operationId']==tool['name'])
            for key in ('description','inputSchema','outputSchema'):assert tool[key]==op[key],(tool['name'],key)
        pdfium=any(o['operationId']=='extractText' and 'pdfium' in o['engines'] for o in discovery['operations'])
        engines=(['pdfium'] if pdfium else [])+(['pdfoxide'] if PDFOXIDE else [])
        preferred=next(iter(engines),None)
        for name,read_only in [('extractText',True),('renderPage',False)]:
            op=next(o for o in discovery['operations'] if o['operationId']==name)
            assert op['engines']==engines
            assert op['status'].startswith('implemented' if engines else 'unavailable')
            if name=='renderPage':
                expected_caps={}
                if pdfium:expected_caps['pdfium']={'includeAnnotations':True,'includeForms':True,'crop':True}
                if PDFOXIDE:expected_caps['pdfoxide']={'includeAnnotations':False,'includeForms':False,'crop':False}
                assert op['engineCapabilities']==expected_caps,op
            tool=next(t for t in tools if t['name']==name);assert tool['annotations']['readOnlyHint']==read_only
        cli=json.loads(subprocess.check_output([str(BIN),'operations']));assert cli==discovery
        assert len(discovery['operations'])==11
        assert discovery['unsupported']==['fillForms','visualSigning','certificateSigning']
        reorder_discovery=next(o for o in discovery['operations'] if o['operationId']=='reorderPages')
        assert reorder_discovery['status'].startswith('implemented')
        reorder_tool=next(t for t in tools if t['name']=='reorderPages')
        assert reorder_tool['annotations']=={'readOnlyHint':False,'destructiveHint':True,'idempotentHint':False,'openWorldHint':False}
        assert http(port,'invalid','/v1/operations')[0]==401
        assert http(port,token,'/v1/operations',extra={'Origin':'https://example.invalid'})[0]==403
        assert http(port,token,'/v1/operations',extra={'Host':'example.invalid'})[0]==403
        assert http(port,token,'/v1/openapi.json')[1]==json.loads((ROOT/'contracts/v1/openapi.json').read_text())
        if routine:assert pdfium,'Routine CI must exercise the bundled PDFium provider'
        corpus=[
          ('extract-text',{'input':{'path':'three.pdf'},'pages':[1,3]},None if engines else 'BACKEND_UNAVAILABLE'),
          ('extract-text',{'input':{'path':'three.pdf'},'pages':[2,1]},'INVALID_REQUEST'),
          ('extract-text',{'input':{'path':'three.pdf'},'pages':[1],'engine':'../engine'},'INVALID_REQUEST'),
          ('render-page',{'input':{'path':'three.pdf'},'page':1,'output':{'path':'page.png'}},None if engines else 'BACKEND_UNAVAILABLE'),
          ('render-page',{'input':{'path':'three.pdf'},'page':0,'output':{'path':'page.png'}},'INVALID_REQUEST'),
          ('render-page',{'input':{'path':'three.pdf'},'page':1,'dpi':301,'output':{'path':'page.png'}},'INVALID_REQUEST'),
          ('inspect',{'input':{'path':'three.pdf'}},None),
          ('inspect',{'input':{'path':'empty.pdf'}},'INVALID_PDF'),
          ('inspect',{'input':{'path':'mixed.pdf'}},None),
          ('inspect',{'input':{'path':'form.pdf'}},None),
          ('inspect',{'input':{'path':'xfa.pdf'}},None),
          ('inspect',{'input':{'path':'signature-marker.pdf'}},None),
          ('inspect',{'input':{'path':'action.pdf'}},None),
          ('inspect',{'input':{'path':'中文路径.pdf'}},None),
          ('inspect',{'input':{'path':'@args.pdf'}},None),
          ('inspect',{'input':{'path':'-flag.pdf'}},None),
          ('inspect',{'input':{'path':'warning.pdf'}},None),
          ('merge',{'inputs':[{'path':'three.pdf'},{'path':'one.pdf'}],'output':{'path':'merged.pdf'}},None),
          ('extract',{'input':{'path':'three.pdf'},'pages':[1,3],'output':{'path':'subset.pdf'}},None),
          ('split',{'input':{'path':'three.pdf'},'parts':[{'pages':[1,2],'output':{'path':'split-a.pdf'}},{'pages':[3],'output':{'path':'split-b.pdf'}}]},None),
          ('split',{'input':{'path':'three.pdf'},'parts':[{'pages':[1],'output':{'path':'split-a.pdf','replaceExisting':True}},{'pages':[2,3],'output':{'path':'split-c.pdf'}}]},None),
          ('split',{'input':{'path':'three.pdf'},'parts':[{'pages':[1],'output':{'path':'split-rollback.pdf'}},{'pages':[2],'output':{'path':'split-b.pdf'}}]},'OUTPUT_EXISTS'),
          ('split',{'input':{'path':'three.pdf'},'parts':[{'pages':[1],'output':{'path':'split-dup.pdf','replaceExisting':True}},{'pages':[2],'output':{'path':'split-dup.pdf','replaceExisting':True}}]},'INVALID_REQUEST'),
          ('split',{'input':{'path':'three.pdf'},'parts':[{'pages':[2,1],'output':{'path':'bad1.pdf'}},{'pages':[3],'output':{'path':'bad2.pdf'}}]},'INVALID_REQUEST'),
          ('split',{'input':{'path':'three.pdf'},'parts':[{'pages':[1],'output':{'path':'bad1.pdf'}},{'pages':[4],'output':{'path':'bad2.pdf'}}]},'INVALID_REQUEST'),
          ('split',{'input':{'path':'one.pdf'},'parts':[{'pages':[1],'output':{'path':'alias.pdf','replaceExisting':True}},{'pages':[1],'output':{'path':'bad2.pdf'}}]},'ACCESS_DENIED'),
          ('split',{'input':{'path':'form.pdf'},'parts':[{'pages':[1],'output':{'path':'bad1.pdf'}},{'pages':[1],'output':{'path':'bad2.pdf'}}]},'FORM_UNSUPPORTED'),
          ('split',{'input':{'path':'signature-marker.pdf'},'parts':[{'pages':[1],'output':{'path':'bad1.pdf'}},{'pages':[1],'output':{'path':'bad2.pdf'}}]},'SIGNED_UNSUPPORTED'),
          ('remove-pages',{'input':{'path':'three.pdf'},'pages':[2],'output':{'path':'trimmed.pdf'}},None),
          ('remove-pages',{'input':{'path':'three.pdf'},'pages':[1,3],'output':{'path':'trimmed.pdf','replaceExisting':True}},None),
          ('remove-pages',{'input':{'path':'three.pdf'},'pages':[1,2,3],'output':{'path':'empty-out.pdf'}},'INVALID_REQUEST'),
          ('remove-pages',{'input':{'path':'three.pdf'},'pages':[4],'output':{'path':'bad.pdf'}},'INVALID_REQUEST'),
          ('remove-pages',{'input':{'path':'form.pdf'},'pages':[1],'output':{'path':'bad.pdf'}},'FORM_UNSUPPORTED'),
          ('remove-pages',{'input':{'path':'signature-marker.pdf'},'pages':[1],'output':{'path':'bad.pdf'}},'SIGNED_UNSUPPORTED'),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[3,1,2],'output':{'path':'reordered.pdf'}},None),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[1,2,3],'output':{'path':'identity-reordered.pdf'}},None),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[2,1,3],'output':{'path':'custom-reordered.pdf'}},None),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[1,2,3],'output':{'path':'reordered.pdf'}},'OUTPUT_EXISTS'),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[1,2],'output':{'path':'short-reorder.pdf'}},'INVALID_REQUEST'),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[0,1,2],'output':{'path':'zero-reorder.pdf'}},'INVALID_REQUEST'),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[1,4,3],'output':{'path':'range-reorder.pdf'}},'INVALID_REQUEST'),
          ('reorder',{'input':{'path':'three.pdf'},'pages':[1,1,3],'output':{'path':'dupe-reorder.pdf'}},'INVALID_REQUEST'),
          ('reorder',{'input':{'path':'one.pdf'},'pages':[1],'output':{'path':'alias.pdf','replaceExisting':True}},'ACCESS_DENIED'),
          ('reorder',{'input':{'path':'form.pdf'},'pages':[1],'output':{'path':'bad.pdf'}},'FORM_UNSUPPORTED'),
          ('reorder',{'input':{'path':'signature-marker.pdf'},'pages':[1],'output':{'path':'bad.pdf'}},'SIGNED_UNSUPPORTED'),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'compressed.pdf'}},None),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'compressed-lossy.pdf'},'mode':'lossy','jpegQuality':75},None),
          ('compress',{'input':{'path':'oversampled.pdf'},'output':{'path':'resampled.pdf'},'maxOutputBytes':400000},None),
          ('compress',{'input':{'path':'oversampled.pdf'},'output':{'path':'resampled-tight.pdf'},'maxOutputBytes':1000},None),
          ('compress',{'input':{'path':'oversampled.pdf'},'output':{'path':'resampled-err.pdf'},'maxOutputBytes':1000,'onTargetMiss':'error'},'SIZE_TARGET_UNMET'),
          ('compress',{'input':{'path':'oversampled.pdf'},'output':{'path':'level-two.pdf'},'compressionLevel':2},None),
          ('compress',{'input':{'path':'bitonal.pdf'},'output':{'path':'bitonal-l3.pdf'},'compressionLevel':3},None),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'bad-compress.pdf'},'mode':'lossless','jpegQuality':75},'INVALID_REQUEST'),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'bad-level.pdf'},'mode':'lossless','compressionLevel':2},'INVALID_REQUEST'),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'bad-level9.pdf'},'compressionLevel':9},'INVALID_REQUEST'),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'bad-lossy1.pdf'},'mode':'lossy','compressionLevel':1},'INVALID_REQUEST'),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'bad-miss.pdf'},'onTargetMiss':'error'},'INVALID_REQUEST'),
          ('compress',{'input':{'path':'three.pdf'},'output':{'path':'bad-target.pdf'},'maxOutputBytes':0},'INVALID_REQUEST'),
          ('compress',{'input':{'path':'form.pdf'},'output':{'path':'bad.pdf'}},'FORM_UNSUPPORTED'),
          ('compress',{'input':{'path':'signature-marker.pdf'},'output':{'path':'bad.pdf'}},'SIGNED_UNSUPPORTED'),
          ('merge',{'inputs':[{'path':'three.pdf'},{'path':'one.pdf'}],'output':{'path':'merged.pdf'}},'OUTPUT_EXISTS'),
          ('extract',{'input':{'path':'three.pdf'},'pages':[2],'output':{'path':'subset.pdf','replaceExisting':True}},None),
          ('inspect',{'input':{'path':'damaged.pdf'}},'INVALID_PDF'),
          ('inspect',{'input':{'path':'truncated.pdf'}},'INVALID_PDF'),
          ('inspect',{'input':{'path':'bad-header.pdf'}},'INVALID_PDF'),
          ('inspect',{'input':{'path':'bad-filter.pdf'}},None),
          ('inspect',{'input':{'path':'bad-filter.pdf'},'deepCheck':True},'INVALID_PDF'),
          ('merge',{'inputs':[{'path':'bad-filter.pdf'},{'path':'one.pdf'}],'output':{'path':'mf.pdf'}},'INVALID_PDF'),
          ('inspect',{'input':{'path':'three.pdf'},'deepCheck':True},None),
          ('inspect',{'input':{'path':'cyclic.pdf'}},'INVALID_PDF'),
          ('inspect',{'input':{'path':'flate-bomb.pdf'}},None),
          ('compress',{'input':{'path':'flate-bomb.pdf'},'output':{'path':'bomb-recompressed.pdf'}},None),
          ('inspect',{'input':{'path':'encrypted.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('inspect',{'input':{'path':'missing.pdf'}},'NOT_FOUND'),
          ('inspect',{'input':{'path':'../one.pdf'}},'ACCESS_DENIED'),
          ('inspect',{'input':{'path':'symlink.pdf'}},'ACCESS_DENIED'),
          ('inspect',{'input':{'path':'https://example.invalid/a.pdf'}},'ACCESS_DENIED'),
          ('inspect',{'input':{'path':'one.pdf'},'extra':True},'INVALID_REQUEST'),
          ('extract',{'input':{'path':'three.pdf'},'pages':[2,1],'output':{'path':'bad.pdf'}},'INVALID_REQUEST'),
          ('extract',{'input':{'path':'three.pdf'},'pages':[1,1],'output':{'path':'bad.pdf'}},'INVALID_REQUEST'),
          ('extract',{'input':{'path':'three.pdf'},'pages':[4],'output':{'path':'bad.pdf'}},'INVALID_REQUEST'),
          ('extract',{'input':{'path':'one.pdf'},'pages':[1],'output':{'path':'alias.pdf','replaceExisting':True}},'ACCESS_DENIED'),
          ('extract',{'input':{'path':'form.pdf'},'pages':[1],'output':{'path':'blocked.pdf'}},'FORM_UNSUPPORTED'),
          ('extract',{'input':{'path':'xfa.pdf'},'pages':[1],'output':{'path':'blocked.pdf'}},'FORM_UNSUPPORTED'),
          ('extract',{'input':{'path':'signature-marker.pdf'},'pages':[1],'output':{'path':'blocked.pdf'}},'SIGNED_UNSUPPORTED'),
          # Protection round trip: encrypt writes locked.pdf into every
          # surface root, then wrong-password, wrong-input and second-pass
          # attempts fail while user and owner passwords both open it.
          ('encrypt',{'input':{'path':'one.pdf'},'password':'synthetic-user-secret','ownerPassword':'synthetic-owner-secret','output':{'path':'locked.pdf'}},None),
          ('inspect',{'input':{'path':'locked.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('compress',{'input':{'path':'locked.pdf'},'output':{'path':'locked-out.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('extract',{'input':{'path':'locked.pdf'},'pages':[1],'output':{'path':'locked-page.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('decrypt',{'input':{'path':'locked.pdf'},'password':'not-the-password','output':{'path':'never.pdf'}},'INVALID_PASSWORD'),
          ('decrypt',{'input':{'path':'one.pdf'},'password':'anything','output':{'path':'never2.pdf'}},'INVALID_REQUEST'),
          ('encrypt',{'input':{'path':'locked.pdf'},'password':'synthetic-user-secret','output':{'path':'twice.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('encrypt',{'input':{'path':'signature-marker.pdf'},'password':'synthetic-user-secret','output':{'path':'signed-locked.pdf'}},'SIGNED_UNSUPPORTED'),
          ('decrypt',{'input':{'path':'locked.pdf'},'password':'synthetic-owner-secret','output':{'path':'opened-owner.pdf'}},None),
          ('decrypt',{'input':{'path':'locked.pdf'},'password':'synthetic-user-secret','output':{'path':'opened.pdf'}},None),
          ('encrypt',{'input':{'path':'annotated.pdf'},'password':'synthetic-user-secret','output':{'path':'locked-form.pdf'}},None),
          ('decrypt',{'input':{'path':'locked-form.pdf'},'password':'synthetic-user-secret','output':{'path':'opened-form.pdf'}},None),
          # Password boundaries: single-character, whitespace (kept
          # verbatim, never stripped) and Unicode all round-trip; the
          # spec's 127-byte bound is enforced in bytes — 127 bytes work,
          # 128 bytes are rejected rather than silently truncated, and a
          # multi-byte password under the character limit can still
          # exceed the byte bound.
          ('encrypt',{'input':{'path':'one.pdf'},'password':'a','output':{'path':'pw-a.pdf'}},None),
          ('decrypt',{'input':{'path':'pw-a.pdf'},'password':'a','output':{'path':'pw-a-open.pdf'}},None),
          ('encrypt',{'input':{'path':'one.pdf'},'password':'  spaced  ','output':{'path':'pw-ws.pdf'}},None),
          ('decrypt',{'input':{'path':'pw-ws.pdf'},'password':'spaced','output':{'path':'pw-ws-stripped.pdf'}},'INVALID_PASSWORD'),
          ('decrypt',{'input':{'path':'pw-ws.pdf'},'password':'  spaced  ','output':{'path':'pw-ws-open.pdf'}},None),
          ('encrypt',{'input':{'path':'one.pdf'},'password':'pä🔒','output':{'path':'pw-uni.pdf'}},None),
          ('decrypt',{'input':{'path':'pw-uni.pdf'},'password':'pä🔒','output':{'path':'pw-uni-open.pdf'}},None),
          ('encrypt',{'input':{'path':'one.pdf'},'password':'x'*127,'output':{'path':'pw-127.pdf'}},None),
          ('encrypt',{'input':{'path':'one.pdf'},'password':'x'*128,'output':{'path':'pw-128.pdf'}},'INVALID_REQUEST'),
          ('encrypt',{'input':{'path':'one.pdf'},'password':'a'*126+'é','output':{'path':'pw-mb.pdf'}},'INVALID_REQUEST'),
          # An intentionally empty user password is an R6 owner-only file:
          # decrypt and read-only operations accept an explicitly empty
          # password, while omitting `password` fails closed.
          ('encrypt',{'input':{'path':'one.pdf'},'password':'','ownerPassword':'synthetic-owner-secret','output':{'path':'owner-only.pdf'}},None),
          ('inspect',{'input':{'path':'owner-only.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('inspect',{'input':{'path':'owner-only.pdf'},'password':''},None),
          ('decrypt',{'input':{'path':'owner-only.pdf'},'password':'','output':{'path':'owner-only-open.pdf'}},None),
          ('decrypt',{'input':{'path':'owner-only.pdf'},'password':'synthetic-owner-secret','output':{'path':'owner-only-owner.pdf'}},None),
          # AX inspectPdf transparency & read-only password closure across CLI/HTTP/MCP.
          ('inspect',{'input':{'path':'tagged.pdf'}},None),
          ('inspect',{'input':{'path':'scan-only.pdf'}},None),
          ('inspect',{'input':{'path':'traced.pdf'}},None),
          ('inspect',{'input':{'path':'mixed-elements.pdf'}},None),
          ('inspect',{'input':{'path':'outline-rich.pdf'}},None),
          ('inspect',{'input':{'path':'outline-huge.pdf'}},None),
          ('inspect',{'input':{'path':'outline-deep.pdf'}},None),
          ('inspect',{'input':{'path':'locked-read.pdf'}},'ENCRYPTED_UNSUPPORTED'),
          ('inspect',{'input':{'path':'locked-read.pdf'},'password':'wrong-password'},'INVALID_PASSWORD'),
          ('inspect',{'input':{'path':'locked-read.pdf'},'password':'read-user-secret'},None),
          ('inspect',{'input':{'path':'locked-read.pdf'},'password':'read-owner-secret'},None),
          # Line breaks in a password reach qpdf intact through the job
          # JSON (a --password-file would carry only the first line); NUL
          # bytes are rejected outright rather than truncating silently.
          ('encrypt',{'input':{'path':'one.pdf'},'password':'one\ntwo','output':{'path':'pw-nl.pdf'}},None),
          ('decrypt',{'input':{'path':'pw-nl.pdf'},'password':'one\ntwo','output':{'path':'pw-nl-open.pdf'}},None),
          ('decrypt',{'input':{'path':'pw-nl.pdf'},'password':'one','output':{'path':'pw-nl-bad.pdf'}},'INVALID_PASSWORD'),
          ('encrypt',{'input':{'path':'one.pdf'},'password':'a\x00b','output':{'path':'pw-nul.pdf'}},'INVALID_REQUEST'),
          # A supplied blank owner password is refused: qpdf rejects it
          # for AES-256 because the output would open without a password.
          ('encrypt',{'input':{'path':'one.pdf'},'password':'p','ownerPassword':'','output':{'path':'pw-bo.pdf'}},'INVALID_REQUEST'),
        ]
        if PDFOXIDE:
            oxide_cases=[
                ('extract-text',{'input':{'path':'mixed.pdf'},'pages':[2],'engine':'pdfoxide'},None),
                ('extract-text',{'input':{'path':'oxide-blank.pdf'},'pages':[1]},None),
                ('extract-text',{'input':{'path':'encrypted.pdf'},'pages':[1]},'ENCRYPTED_UNSUPPORTED'),
                ('extract-text',{'input':{'path':'truncated.pdf'},'pages':[1]},'INVALID_PDF'),
                ('extract-text',{'input':{'path':'missing.pdf'},'pages':[1],'engine':'not-installed'},'BACKEND_UNAVAILABLE'),
                ('render-page',{'input':{'path':'oversized.pdf'},'page':1,'dpi':72,'output':{'path':'oversized.png'}},'LIMIT_EXCEEDED'),
                ('render-page',{'input':{'path':'crop.pdf'},'page':1,'dpi':72,'engine':'pdfoxide','output':{'path':'crop.png'}},None),
                ('render-page',{'input':{'path':'custom-unit.pdf'},'page':1,'dpi':72,'output':{'path':'custom-unit.png'}},'UNSUPPORTED_OPERATION'),
                ('render-page',{'input':{'path':'default-unit.pdf'},'page':1,'dpi':72,'output':{'path':'default-unit.png'}},None),
                ('render-page',{'input':{'path':'null-unit.pdf'},'page':1,'dpi':72,'output':{'path':'null-unit.png'}},None),
                ('render-page',{'input':{'path':'annotation.pdf'},'page':1,'dpi':72,'output':{'path':'oxide-annotation.png'}},None),
                ('render-page',{'input':{'path':'oxide-blank.pdf'},'page':1,'dpi':72,'output':{'path':'blank.png'}},None),
                ('render-page',{'input':{'path':'crop.pdf'},'page':1,'dpi':72,'output':{'path':'crop.png'}},'OUTPUT_EXISTS'),
                ('extract-text',{'input':{'path':'locked-read.pdf'},'pages':[1],'password':'read-user-secret'},None),
                ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'includeAnnotations':True,'output':{'path':'oxide-annots.png'}},'UNSUPPORTED_OPERATION'),
                ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'includeForms':True,'output':{'path':'oxide-forms.png'}},'UNSUPPORTED_OPERATION'),
                ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'crop':{'left':0,'bottom':0,'right':100,'top':100},'output':{'path':'oxide-crop.png'}},'UNSUPPORTED_OPERATION'),
            ]
            for _,request,_ in oxide_cases:request.setdefault('engine','pdfoxide')
            corpus.extend(oxide_cases)
        if os.environ.get('ANPDF_EDGE_FIXTURES'):
            corpus.extend([
              ('inspect',{'input':{'path':'chinese.pdf'}},None),
              ('extract',{'input':{'path':'chinese.pdf'},'pages':[1],'output':{'path':'cjk-output.pdf'}},None),
              ('inspect',{'input':{'path':'signed.pdf'}},None),
              ('inspect',{'input':{'path':'tampered.pdf'}},None),
              ('extract',{'input':{'path':'signed.pdf'},'pages':[1],'output':{'path':'blocked.pdf'}},'SIGNED_UNSUPPORTED'),
              ('extract',{'input':{'path':'tampered.pdf'},'pages':[1],'output':{'path':'blocked.pdf'}},'SIGNED_UNSUPPORTED')])
        corpus.extend([
          ('inspect',{'input':{'path':'large-attachment.pdf'}},None),
          ('extract',{'input':{'path':'large-attachment.pdf'},'pages':[1],'output':{'path':'large-extract.pdf'}},None),
          ('extract',{'input':{'path':'large-attachment.pdf'},'pages':[1],'output':{'path':'large-unmet.pdf'},'preserve':{'attachments':True}},'PRESERVATION_UNMET'),
          ('extract',{'input':{'path':'primary.pdf'},'pages':[1,3],'output':{'path':'rich-extract.pdf'},'preserve':{'metadata':True,'bookmarks':True,'annotations':True,'attachments':True}},None),
          ('remove-pages',{'input':{'path':'primary.pdf'},'pages':[1,3],'output':{'path':'rich-remove.pdf'}},None),
          ('reorder',{'input':{'path':'primary.pdf'},'pages':[3,1,2],'output':{'path':'rich-reorder.pdf'},'preserve':{'metadata':True,'bookmarks':True,'annotations':True,'attachments':True}},None),
          ('merge',{'inputs':[{'path':'primary.pdf'},{'path':'secondary.pdf'}],'output':{'path':'rich-merge.pdf'}},None),
          ('merge',{'inputs':[{'path':'primary.pdf'},{'path':'one.pdf'}],'output':{'path':'rich-primary.pdf'},'preserve':{'metadata':True,'bookmarks':True,'annotations':True,'attachments':True}},None),
          ('merge',{'inputs':[{'path':'one.pdf'},{'path':'primary.pdf'}],'output':{'path':'rich-secondary.pdf'}},None),
          ('merge',{'inputs':[{'path':'primary.pdf'},{'path':'secondary.pdf'}],'output':{'path':'unmet.pdf'},'preserve':{'metadata':True}},'PRESERVATION_UNMET'),
          ('remove-pages',{'input':{'path':'primary.pdf'},'pages':[1,3],'output':{'path':'unmet.pdf'},'preserve':{'bookmarks':True}},'PRESERVATION_UNMET'),
          ('split',{'input':{'path':'primary.pdf'},'parts':[{'pages':[1,2,3],'output':{'path':'unmet-split-a.pdf'}},{'pages':[2],'output':{'path':'unmet-split-b.pdf'}}],'preserve':{'bookmarks':True}},'PRESERVATION_UNMET'),
          ('split',{'input':{'path':'primary.pdf'},'parts':[{'pages':[1,3],'output':{'path':'rich-split-a.pdf'}},{'pages':[2],'output':{'path':'rich-split-b.pdf'}}]},None),
          ('compress',{'input':{'path':'compressed.pdf'},'output':{'path':'fallback.pdf'}},None),
          ('compress',{'input':{'path':'compressed.pdf'},'output':{'path':'larger.pdf'},'allowLargerOutput':True},None),
        ])
        if pdfium:
            corpus.extend([
              ('compress',{'input':{'path':'layered-fixture.pdf'},'output':{'path':'layered-result.pdf'},'mode':'layered','maxOutputBytes':1},None),
              ('compress',{'input':{'path':'one.pdf'},'output':{'path':'layered-miss.pdf'},'mode':'layered','maxOutputBytes':1,'onTargetMiss':'error'},'SIZE_TARGET_UNMET'),
              ('compress',{'input':{'path':'traced-rotated.pdf'},'output':{'path':'rotated-target.pdf'},'maxOutputBytes':10000},None),
              ('compress',{'input':{'path':'traced-cropped.pdf'},'output':{'path':'cropped-target.pdf'},'maxOutputBytes':10000},None),
              ('extract-text',{'input':{'path':'text-geometry.pdf'},'pages':[1,2,3]},None),
              ('extract-text',{'input':{'path':'blank.pdf'},'pages':[1],'engine':'pdfium'},None),
              ('extract-text',{'input':{'path':'three.pdf'},'pages':[4]},'INVALID_REQUEST'),
              ('render-page',{'input':{'path':'three.pdf'},'page':4,'output':{'path':'missing.png'}},'INVALID_REQUEST'),
              ('render-page',{'input':{'path':'huge.pdf'},'page':1,'dpi':300,'output':{'path':'huge.png'}},'LIMIT_EXCEEDED'),
              ('render-page',{'input':{'path':'three.pdf'},'page':1,'dpi':72,'engine':'pdfium','output':{'path':'small.png'}},None),
              ('render-page',{'input':{'path':'render-geometry.pdf'},'page':1,'dpi':101,'engine':'pdfium','output':{'path':'geometry.png'}},None),
              ('render-page',{'input':{'path':'blank.pdf'},'page':1,'dpi':72,'output':{'path':'blank-render.png'}},None),
              ('render-page',{'input':{'path':'annotated.pdf'},'page':1,'dpi':72,'output':{'path':'annotation.png'}},None),
              ('extract-text',{'input':{'path':'three.pdf'},'pages':[1],'engine':'absent'},'BACKEND_UNAVAILABLE'),
              # A tight target on traced-graphics pages resampling cannot
              # reach: positive-evidence rasterization rebuilds them.
              ('compress',{'input':{'path':'traced.pdf'},'output':{'path':'traced-target.pdf'},'maxOutputBytes':50000},None),
              ('compress',{'input':{'path':'traced.pdf'},'output':{'path':'traced-lossless.pdf'},'mode':'lossless','maxOutputBytes':50000},None),
              ('compress',{'input':{'path':'traced.pdf'},'output':{'path':'traced-lossless.pdf','replaceExisting':True},'mode':'lossless','maxOutputBytes':1,'onTargetMiss':'error'},'SIZE_TARGET_UNMET'),
              ('inspect',{'input':{'path':'traced-target.pdf'}},None),
              # Same-page conservatism: photo+text+link+line-art page keeps its
              # objects; only the isolated traced page is rebuilt.
              ('compress',{'input':{'path':'mixed-elements.pdf'},'output':{'path':'mixed-target.pdf'},'maxOutputBytes':30000},None),
              ('inspect',{'input':{'path':'mixed-target.pdf'}},None),
              # Tagged structure is document-level protection: rasterize bails.
              ('compress',{'input':{'path':'tagged.pdf'},'output':{'path':'tagged-target.pdf'},'maxOutputBytes':200},None),
              # Read-only password closure on extractText and renderPage.
              ('extract-text',{'input':{'path':'locked-read.pdf'},'pages':[1]},'ENCRYPTED_UNSUPPORTED'),
              ('extract-text',{'input':{'path':'locked-read.pdf'},'pages':[1],'password':'wrong'},'INVALID_PASSWORD'),
              ('extract-text',{'input':{'path':'locked-read.pdf'},'pages':[1],'password':'read-user-secret'},None),
              ('extract-text',{'input':{'path':'locked-read.pdf'},'pages':[1],'password':'read-owner-secret'},None),
              ('extract-text',{'input':{'path':'owner-only.pdf'},'pages':[1],'password':''},None),
              ('render-page',{'input':{'path':'locked-read.pdf'},'page':1,'dpi':72,'output':{'path':'locked-render-denied.png'}},'ENCRYPTED_UNSUPPORTED'),
              ('render-page',{'input':{'path':'locked-read.pdf'},'page':1,'dpi':72,'password':'wrong','output':{'path':'locked-render-badpw.png'}},'INVALID_PASSWORD'),
              ('render-page',{'input':{'path':'locked-read.pdf'},'page':1,'dpi':72,'password':'read-user-secret','output':{'path':'locked-render.png'}},None),
              # renderPage optional controls: includeAnnotations, includeForms, and crop.
              ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'output':{'path':'avf-none.png'}},None),
              ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'includeAnnotations':True,'output':{'path':'avf-annot.png'}},None),
              ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'includeForms':True,'output':{'path':'avf-form.png'}},None),
              ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'includeAnnotations':True,'includeForms':True,'output':{'path':'avf-both.png'}},None),
              ('render-page',{'input':{'path':'annot-vs-form.pdf'},'page':1,'dpi':72,'includeAnnotations':True,'crop':{'left':20,'bottom':30,'right':100,'top':110},'output':{'path':'avf-crop-red.png'}},None),
              ('render-page',{'input':{'path':'huge.pdf'},'page':1,'dpi':300,'crop':{'left':0,'bottom':0,'right':144,'top':144},'output':{'path':'huge-cropped.png'}},None),
              ('render-page',{'input':{'path':'three.pdf'},'page':1,'dpi':72,'crop':{'left':100,'bottom':0,'right':50,'top':100},'output':{'path':'crop-inverted.png'}},'INVALID_REQUEST'),
              ('render-page',{'input':{'path':'three.pdf'},'page':1,'dpi':72,'crop':{'left':400,'bottom':0,'right':500,'top':100},'output':{'path':'crop-oob.png'}},'INVALID_REQUEST'),
              ('render-page',{'input':{'path':'three.pdf'},'page':1,'dpi':72,'crop':{'left':100.0,'bottom':100.0,'right':100.0+1e-12,'top':120.0},'output':{'path':'crop-tiny.png'}},'INVALID_REQUEST'),
            ])
            if os.environ.get('ANPDF_TEST_FONT'):
                corpus.append(('extract-text',{'input':{'path':'provider-cjk.pdf'},'pages':[1]},None))
        else:
            corpus.append(('compress',{'input':{'path':'layered-fixture.pdf'},'output':{'path':'layered-result.pdf'},'mode':'layered'},'BACKEND_UNAVAILABLE'))
        corpus.append(('compress',{'input':{'path':'one.pdf'},'output':{'path':'bad-layered.pdf'},'mode':'layered','compressionLevel':2},'INVALID_REQUEST'))
        corpus.append(('reorder',{'input':{'path':'tagged-reorder.pdf'},'pages':[2,1],'output':{'path':'tagged-reordered.pdf'}},'PRESERVATION_UNKNOWN'))
        corpus.append(('reorder',{'input':{'path':'tagged-reorder.pdf'},'pages':[1,2],'output':{'path':'tagged-identity.pdf'}},None))
        shallow=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'three.pdf'}})]))
        deep=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'three.pdf'},'deepCheck':True})]))
        assert any(w['code']=='STREAM_DECODE_UNCHECKED' for w in shallow['warnings'])
        assert not any(w['code']=='STREAM_DECODE_UNCHECKED' for w in deep['warnings'])
        originals={surface:{f.name:digest(f) for f in root.glob('*.pdf')} for surface,root in roots.items()}
        responses={}
        inspect_responses={}
        # Keep one real run of each costly compression technique. Cheaper
        # compress cases below still compare all three transport envelopes.
        cli_only={'resampled.pdf','traced-target.pdf'} if routine else set()
        if routine:
            full_only={'resampled-tight.pdf','resampled-err.pdf','level-two.pdf','bitonal-l3.pdf','mixed-target.pdf'}
            corpus=[(cmd,req,err) for cmd,req,err in corpus
                    if req.get('output',{}).get('path') not in full_only
                    and not (cmd=='inspect' and req['input']['path'] in {'mixed-target.pdf','traced-target.pdf'})]
        for n,(command,request,error) in enumerate(corpus,10):
            op={'inspect':'inspectPdf','merge':'mergePdf','extract':'extractPdf','split':'splitPdf','remove-pages':'removePages','reorder':'reorderPages','compress':'compressPdf','extract-text':'extractText','render-page':'renderPage','encrypt':'encryptPdf','decrypt':'decryptPdf'}[command]
            if command in ('encrypt','decrypt') or 'password' in request or 'ownerPassword' in request:
                # Secrets never ride argv: the CLI surface takes the request
                # through a private file instead of --request-json.
                req_file=roots['cli']/'request-secret.json';req_file.write_text(json.dumps(request));req_file.chmod(0o600)
                cli=subprocess.run([str(BIN),command,'--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-file',str(req_file)],capture_output=True,text=True)
            else:
                cli=subprocess.run([str(BIN),command,'--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps(request)],capture_output=True,text=True)
            assert bool(cli.returncode)==bool(error),(n,command,cli.returncode,cli.stderr,cli.stdout);a=json.loads(cli.stderr if error else cli.stdout)
            assert not (cli.stdout if error else cli.stderr),(n,'framing')
            output=request.get('output',{}).get('path')
            if output in cli_only:
                assert error is None and a['operationId']==op,(n,a)
                responses[output]=a
                for name,h in originals['cli'].items():assert digest(roots['cli']/name)==h,(n,'input changed',name)
                continue
            try:status,b=http(port,token,'/v1/'+{'reorder':'reorder-pages'}.get(command,command),request,timeout=60 if request.get('input',{}).get('path')=='large-attachment.pdf' else (180 if command=='compress' and request.get('maxOutputBytes') else 30 if command=='compress' else 15))
            except TimeoutError as e:raise AssertionError((n,command,request.get('input'),'HTTP timeout')) from e
            mcp_send(mcp,{'jsonrpc':'2.0','id':n,'method':'tools/call','params':{'name':op,'arguments':request}})
            result=mcp_read(mcp)['result'];c=json.loads(result['content'][0]['text'])
            assert result['isError']==bool(error)
            if not error:assert result['structuredContent']==c
            if not error and command in ('encrypt','decrypt'):
                # Encryption randomizes salts and file IDs, and each surface's
                # locked.pdf differs — envelopes agree in shape, not bytes.
                for r in (a,b,c):r['result'].pop('sha256');r['result'].pop('bytes')
            if not error and command=='inspect' and request['input']['path']=='owner-only.pdf':
                for r in (a,b,c):r['result'].pop('sha256')
            assert a==b==c,(n,'surface mismatch',a,b,c)
            if error:assert a['error']['code']==error,(n,a)
            else:assert status==200
            if not error and command in ('extract-text','render-page'):
                assert a['result']['engine']==request.get('engine',preferred)
            if not error and command=='extract-text' and a['result']['engine']=='pdfoxide':
                expected={'three.pdf':['PAGE-A','PAGE-C'],'mixed.pdf':['ROTATE-B'],'oxide-blank.pdf':[''],'locked-read.pdf':['LOCKED-PAGE-ONE']}[request['input']['path']]
                pages=a['result']['pages'];assert [p['page'] for p in pages]==request['pages']
                for page,label in zip(pages,expected):
                    assert page['text'].strip()==label,(label,page)
                    if not label:
                        assert page['spans']==[]
                    else:
                        spans=page['spans'];assert ''.join(s['text'] for s in spans)==label,(label,spans)
                        bounds=spans[0]['bounds'];assert 39 <= bounds['left'] <= 41 and 100 <= bounds['bottom'] <= 125,bounds
            if not error and command=='render-page' and a['result']['engine']=='pdfoxide':
                result=a['result'];name=request['output']['path']
                assert result['engine']=='pdfoxide' and result['mediaType']=='image/png'
                assert (result['width'],result['height'])==((600,400) if name=='page.png' else (80,150))
                assert result['dpi']==request.get('dpi',144)
                for root in roots.values():
                    png=root/name
                    assert png.read_bytes()[:8]==b'\x89PNG\r\n\x1a\n'
                    assert png.stat().st_size==result['bytes'] and digest(png)==result['sha256']
            if error=='BACKEND_UNAVAILABLE':assert status==503 and cli.returncode==8
            if not error and 'output' in request:responses[request['output']['path']]=a
            if not error and command=='inspect':inspect_responses[(request['input']['path'],'password' in request)]=a
            if not error and command=='extract-text' and a['result']['engine']=='pdfium':
                pages=a['result']['pages'];assert [p['page'] for p in pages]==request['pages']
                if request['input']['path']=='blank.pdf':assert pages[0]['text']=='' and pages[0]['spans']==[]
                else:
                    expected={'provider-cjk.pdf':'中文页面测试','locked-read.pdf':'LOCKED-PAGE-ONE','owner-only.pdf':'PAGE-ONE'}.get(request['input']['path'],'PAGE-A')
                    assert expected in pages[0]['text'],pages
                    assert expected in ''.join(s['text'] for s in pages[0]['spans']),pages
                    for p in pages:
                        assert all(s['text'] in p['text'] for s in p['spans']),p
                        for span in p['spans']:
                            b=span['bounds'];offset=500 if request['input']['path']=='text-geometry.pdf' and p['page']==1 else 0
                            assert offset<=b['left']<b['right']<=offset+360 and 0<=b['bottom']<b['top']<=(800 if offset else 200)
            if not error and command=='render-page' and a['result']['engine']=='pdfium':
                name=request['output']['path']
                custom_dims={'geometry.png':(113,211),'avf-crop-red.png':(80,80),'huge-cropped.png':(600,600)}
                expected=custom_dims.get(name,(300,200) if request.get('dpi')==72 else (600,400))
                for root in roots.values():
                    data=(root/name).read_bytes();assert data[:8]==b'\x89PNG\r\n\x1a\n'
                    assert (int.from_bytes(data[16:20],'big'),int.from_bytes(data[20:24],'big'))==expected
                    if name=='geometry.png':
                        # Crop origin (20,30) and clockwise rotation put the
                        # red rectangle at x=10..40, y=20..70 from the top left.
                        with Image.open(io.BytesIO(data)) as image:
                            bounds=image.convert('L').point(lambda x:255 if x<128 else 0).getbbox()
                        assert bounds and all(abs(a-b)<=1 for a,b in zip(bounds,(14,28,56,98))),bounds
            for surface,root in roots.items():
                for name,h in originals[surface].items():assert digest(root/name)==h,(n,'input changed',name)
        progress('corpus-complete')
        for root in roots.values():
            assert (root/'page.png').exists()==bool(engines)
            if PDFOXIDE:
                assert not (root/'oversized.png').exists()
                assert not (root/'custom-unit.png').exists()
                assert digest(root/'default-unit.png')==digest(root/'crop.png')
                assert digest(root/'null-unit.png')==digest(root/'crop.png')
                assert digest(root/'crop.png')==digest(root/'oxide-annotation.png')!=digest(root/'blank.png')
        assert all(not (root/name).exists() for root in roots.values() for name in ['missing.png','huge.png','locked-render-denied.png','locked-render-badpw.png','crop-inverted.png','crop-oob.png','crop-tiny.png','oxide-annots.png','oxide-forms.png','oxide-crop.png'])
        assert all(not list(root.glob('*unlocked*')) for root in roots.values())
        # Verify AX inspectPdf fields (tagged, outline, metadata, fontCount/imageCount) identically with or without PDFium.
        assert inspect_responses[('tagged.pdf',False)]['result']['tagged'] is True
        assert inspect_responses[('scan-only.pdf',False)]['result']['tagged'] is False
        assert inspect_responses[('scan-only.pdf',False)]['result']['pages']==[{'pageNumber':1,'rotation':0,'widthPoints':300.0,'heightPoints':200.0,'annotationCount':0,'fontCount':0,'imageCount':1}]
        assert all(p['fontCount']==0 and p['imageCount']==0 for p in inspect_responses[('traced.pdf',False)]['result']['pages'])
        me_pages=inspect_responses[('mixed-elements.pdf',False)]['result']['pages']
        assert (me_pages[0]['fontCount'],me_pages[0]['imageCount'])==(0,0) and (me_pages[1]['fontCount'],me_pages[1]['imageCount'],me_pages[1]['annotationCount'])==(1,1,1),me_pages
        orich=inspect_responses[('outline-rich.pdf',False)]['result']
        assert orich['hasOutline'] is True and 'outlineTruncated' not in orich,orich
        assert orich['outline']==[
            {'title':'Chapter 1','level':1,'page':1},
            {'title':'Section 1.1','level':2,'page':2},
            {'title':'Chapter 2','level':1,'page':3},
            {'title':'External Annex','level':1},
        ],orich['outline']
        assert orich['metadata']=={
            'title':'Outline Contract',
            'author':'Synthetic Author',
            'subject':'AX Transparency',
            'keywords':'ax, outline, metadata',
            'creator':'Synthetic Creator',
            'producer':'Synthetic Producer',
            'creationDate':'D:20260102030405Z',
            'modDate':'D:20260103040506Z',
        },orich['metadata']
        ohuge=inspect_responses[('outline-huge.pdf',False)]
        assert ohuge['result']['hasOutline'] is True and ohuge['result']['outlineTruncated'] is True
        assert len(ohuge['result']['outline'])==1000 and ohuge['result']['outline'][0]=={'title':'Item 1','level':1,'page':1} and ohuge['result']['outline'][-1]=={'title':'Item 1000','level':1,'page':1}
        assert any(w['code']=='OUTLINE_TRUNCATED' for w in ohuge['warnings']),ohuge['warnings']
        odeep=inspect_responses[('outline-deep.pdf',False)]
        assert odeep['result']['hasOutline'] is True and odeep['result']['outlineTruncated'] is True
        assert len(odeep['result']['outline'])==32 and odeep['result']['outline'][0]=={'title':'Depth 1','level':1,'page':1} and odeep['result']['outline'][-1]=={'title':'Depth 32','level':32,'page':1}
        assert any(w['code']=='OUTLINE_TRUNCATED' for w in odeep['warnings']),odeep['warnings']
        lread=inspect_responses[('locked-read.pdf',True)]['result']
        assert lread['encrypted'] is True and lread['outline']==orich['outline'] and lread['metadata']==orich['metadata'],lread
        if pdfium:
            for root in roots.values():
                assert (root/'annotation.png').read_bytes()==(root/'blank-render.png').read_bytes()
                for fname,want_red,want_blue in [
                    ('avf-none.png',False,False),
                    ('avf-annot.png',True,False),
                    ('avf-form.png',False,True),
                    ('avf-both.png',True,True),
                ]:
                    with Image.open(root/fname) as im:
                        rgba=im.convert('RGBA')
                        sq=rgba.getpixel((60,130))
                        wg=rgba.getpixel((220,130))
                        assert (sq[0]>200 and sq[1]<50)==want_red,(fname,sq)
                        assert (wg[2]>200 and wg[0]<50)==want_blue,(fname,wg)
                with Image.open(root/'avf-crop-red.png') as im:
                    rgba=im.convert('RGBA')
                    assert rgba.size==(80,80) and rgba.getpixel((40,40))[0]>200 and rgba.getpixel((40,40))[1]<50
                with Image.open(root/'huge-cropped.png') as im:
                    assert im.size==(600,600)
                with Image.open(root/'small.png') as small, Image.open(root/'page.png') as large:
                    # The same page at 144 dpi must move and scale the ink, not
                    # just add blank pixels around its 72 dpi rendering.
                    low=small.convert('L').point(lambda x:255 if x<128 else 0).getbbox()
                    high=large.convert('L').point(lambda x:255 if x<128 else 0).getbbox()
                    assert low and high and all(abs(2*a-b)<=3 for a,b in zip(low,high)),(low,high)
            req=json.dumps({'input':{'path':'three.pdf'},'pages':[1],'engine':'pdfium'})
            r=subprocess.run([str(BIN),'extract-text','--root',str(roots['cli']),'--pdfium-lib',str(base/'missing-library'),'--request-json',req],capture_output=True,text=True)
            assert r.returncode==8 and json.loads(r.stderr)['error']['code']=='BACKEND_UNAVAILABLE' and not r.stdout
            for command in ['operations','completions']:
                args=[str(BIN),command]+(['bash'] if command=='completions' else [])
                assert 'pdfium-worker' not in subprocess.check_output(args,text=True)
        # Independent semantic page order, not just matching hashes.
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'merged.pdf'),'-']).decode()
        assert [text.index(s) for s in ['PAGE-A','PAGE-B','PAGE-C','PAGE-ONE']]==sorted(text.index(s) for s in ['PAGE-A','PAGE-B','PAGE-C','PAGE-ONE'])
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'subset.pdf'),'-']).decode();assert 'PAGE-B' in text and 'PAGE-A' not in text
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'split-a.pdf'),'-']).decode();assert 'PAGE-A' in text and 'PAGE-B' not in text
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'split-c.pdf'),'-']).decode();assert text.index('PAGE-B')<text.index('PAGE-C') and 'PAGE-A' not in text
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'trimmed.pdf'),'-']).decode();assert 'PAGE-B' in text and 'PAGE-A' not in text and 'PAGE-C' not in text
        for name,markers in [('reordered.pdf',['PAGE-C','PAGE-A','PAGE-B']),('identity-reordered.pdf',['PAGE-A','PAGE-B','PAGE-C']),('custom-reordered.pdf',['PAGE-B','PAGE-A','PAGE-C'])]:
            text=subprocess.check_output(['pdftotext',str(roots['cli']/name),'-']).decode();positions=[text.index(x) for x in markers];assert positions==sorted(positions),(name,text)
        # Pinned-backend structural outputs are deterministic regression
        # regression goldens for the qualified backend. Encryption is
        # intentionally excluded because its salts are random.
        golden={
            'merged.pdf':'d176bcc423950c8ebffc1054043130a9aa420a82cb95b167fab95e31536c8cb6',
            'subset.pdf':'4ac6aeaa2f0700f83f93015220ebcd6efaacb775855d5b851ff8600891de2e29',
            'trimmed.pdf':'4ac6aeaa2f0700f83f93015220ebcd6efaacb775855d5b851ff8600891de2e29',
            'reordered.pdf':'69fdbc2d70a4e300df4bc81be6f570aa3a3edaeb35ac366c0e40275cb21c73cb',
            'identity-reordered.pdf':'375909b64c61c6dcfeadd2ba4799b44f96bc4e94c8797d7397ebf6853ca9d8f0',
            'custom-reordered.pdf':'d4efbe6e01e8a02aaa09bb66a87074c770a59b9beba87512c9b6a0e2ef1bff55',
        }
        for surface,root in roots.items():
            for name,want in golden.items():assert digest(root/name)==want,(surface,name,digest(root/name))
        # The decrypt round trip restores the semantic page content.
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'opened.pdf'),'-']).decode();assert 'PAGE-ONE' in text
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'compressed.pdf'),'-']).decode();assert [text.index(s) for s in ['PAGE-A','PAGE-B','PAGE-C']]==sorted(text.index(s) for s in ['PAGE-A','PAGE-B','PAGE-C'])
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'compressed-lossy.pdf'),'-']).decode();assert [text.index(s) for s in ['PAGE-A','PAGE-B','PAGE-C']]==sorted(text.index(s) for s in ['PAGE-A','PAGE-B','PAGE-C'])
        comp_res=json.loads(subprocess.check_output([str(BIN),'compress','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'three.pdf'},'output':{'path':'compressed.pdf','replaceExisting':True}})]))['result']
        assert comp_res['mode']=='lossless' and comp_res['pageCount']==3 and comp_res['savedBytes']==comp_res['inputBytes']-comp_res['bytes'] and comp_res['savedBytes']>0
        recomp=json.loads(subprocess.check_output([str(BIN),'compress','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'compressed.pdf'},'output':{'path':'recompressed.pdf'}})]))
        assert recomp['result']['outputSource']=='original' and recomp['result']['sha256']==digest(roots['cli']/'compressed.pdf') and recomp['result']['savedBytes']==0 and recomp['result']['compressionRatio']==1.0 and any(w['code']=='NO_SIZE_REDUCTION' for w in recomp['warnings'])
        expected={
          'rich-extract.pdf':('preserved','preserved','preserved','preserved'),
          'rich-remove.pdf':('preserved','omitted','absent','preserved'),
          'rich-reorder.pdf':('preserved','preserved','preserved','preserved'),
          'rich-merge.pdf':('omitted','omitted','preserved','omitted'),
          'rich-primary.pdf':('preserved','preserved','preserved','preserved'),
          'rich-secondary.pdf':('omitted','omitted','preserved','omitted'),
        }
        for root in roots.values():
            assert not (root/'large-unmet.pdf').exists()
            assert len(subprocess.check_output([str(QPDF),'--show-attachment=large.txt',str(root/'large-extract.pdf')]))==33*1024*1024
            primary=qpdf_features(root/'primary.pdf')
            for name,statuses in expected.items():
                report=responses[name];features=qpdf_features(root/name)
                assert report['result']['preservation']==dict(zip(['metadata','bookmarks','annotations','attachments'],statuses)),(name,report)
                assert features['annotations']=={'rich-extract.pdf':[1,1],'rich-remove.pdf':[0],'rich-reorder.pdf':[1,1,0],'rich-merge.pdf':[1,0,1,1,0,1],'rich-primary.pdf':[1,0,1,0],'rich-secondary.pdf':[0,1,0,1]}[name],(name,features)
                if name!='rich-secondary.pdf':
                    assert features['metadata']==primary['metadata'] and features['xmp']==primary['xmp'] and features['attachments']==primary['attachments']
                else:assert features['metadata']=={} and not features['xmp'] and not features['attachments'] and not features['outlines']
                if name=='rich-remove.pdf':assert features['outlines']==[('First page',None),('Last page',None)]
                elif name=='rich-reorder.pdf':assert features['outlines']==[('First page',2),('Last page',1)]
                elif name=='rich-extract.pdf':assert features['outlines']==[('First page',1),('Last page',2)]
                elif name!='rich-secondary.pdf':assert features['outlines']==primary['outlines']
                omitted=[key for key,value in report['result']['preservation'].items() if value=='omitted']
                warnings=[w for w in report['warnings'] if w['code']=='PRESERVATION_OMITTED']
                assert len(warnings)==bool(omitted)
                if omitted:assert all(key in warnings[0]['message'] for key in omitted)
            for name in ['unmet.pdf','unmet-split-a.pdf','unmet-split-b.pdf']:assert not (root/name).exists()
            assert digest(root/'fallback.pdf')==digest(root/'compressed.pdf')
        assert responses['fallback.pdf']['result']['outputSource']=='original'
        assert responses['large-extract.pdf']['result']['preservation']['attachments']=='omitted'
        assert any(w['code']=='PRESERVATION_OMITTED' and 'attachments' in w['message'] for w in responses['large-extract.pdf']['warnings'])
        assert responses['larger.pdf']['result']['outputSource']=='compressed' and responses['larger.pdf']['result']['bytes']>=responses['larger.pdf']['result']['inputBytes']
        resampled=responses['resampled.pdf']['result']
        assert resampled['targetBytes']==400000 and resampled['targetMet'] is True and 'image-downsample' in resampled['techniques'] and resampled['mode']=='lossy'
        if not routine:
            tight=responses['resampled-tight.pdf']
            assert tight['result']['targetMet'] is False and 'image-downsample' in tight['result']['techniques'] and any(w['code']=='SIZE_TARGET_UNMET' for w in tight['warnings'])
            assert 'image-downsample' in responses['level-two.pdf']['result']['techniques']
            assert 'image-downsample' in responses['bitonal-l3.pdf']['result']['techniques']
        if pdfium:
            # Traced-graphics pages resampling cannot shrink: rasterize
            # rebuilds them and the tight target is met.
            traced=responses['traced-target.pdf']['result']
            assert traced['targetMet'] is True and 'pageRasterization' in traced['techniques'],traced
            assert any(w['code']=='PAGE_RASTERIZED' for w in responses['traced-target.pdf']['warnings'])
            ins=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'traced-target.pdf'}})]))
            assert ins['result']['pageCount']==2 and all(p['widthPoints']==238 and p['heightPoints']==337 for p in ins['result']['pages'])
            rebuilt=PdfReader(roots['cli']/'traced-target.pdf')
            assert all(len(page.images)==1 for page in rebuilt.pages)
            layered=responses['layered-result.pdf']['result']
            assert layered['mode']=='layered' and 'layeredRasterization' in layered['techniques'],layered
            assert layered['targetMet'] is False and 'image-downsample' not in layered['techniques'],layered
            warnings=[w for w in responses['layered-result.pdf']['warnings'] if w['code'] in ('SIZE_TARGET_UNMET','IMAGE_RESAMPLE_LIMITED')]
            assert len(warnings)==1 and warnings[0]['code']=='SIZE_TARGET_UNMET' and '400 DPI' in warnings[0]['message'],warnings
            layered_path=roots['cli']/'layered-result.pdf'
            doc=PdfReader(layered_path)
            xobjects=doc.pages[0]['/Resources']['/XObject']
            layers={(x.get_object()['/BitsPerComponent'],x.get_object()['/ColorSpace']) for x in xobjects.values()}
            assert layers=={(1,'/DeviceGray'),(8,'/DeviceGray'),(8,'/DeviceRGB')},layers
            assert not (roots['cli']/'layered-miss.pdf').exists()
            assert 'LIVE-TEXT-ANCHOR' in doc.pages[1].extract_text() and len(doc.pages[1]['/Annots'])==1
            png=subprocess.check_output(['pdftoppm','-f','1','-l','1','-r','144','-png','-singlefile',str(layered_path)])
            with Image.open(io.BytesIO(png)) as image:
                assert max(image.getpixel((60,156)))<30 # dark anchor
                assert 180<image.convert('L').crop((100,211,101,216)).getextrema()[0]<230 # faint rule, not white or black
                r,g,b=image.getpixel((368,234))
                assert b>150 and b>g>r # off-center color patch
            fine=subprocess.check_output(['pdftoppm','-f','1','-l','1','-r','400','-png','-singlefile',str(layered_path)])
            with Image.open(io.BytesIO(fine)) as image:
                assert 235<=image.convert('L').crop((300,1750,400,1790)).getextrema()[0]<=248
                assert any(r>=250 and r-g>=20 and g-b>=5 for r,g,b in image.crop((1164,1750,1183,1765)).getdata())
            for geometry in ('rotated','cropped'):
                report=responses[geometry+'-target.pdf']
                assert not report['result']['targetMet'] and 'pageRasterization' not in report['result']['techniques'],report
                assert any(w['code']=='PAGE_RASTERIZATION_SKIPPED' for w in report['warnings']),report
                before,after=(subprocess.check_output(['pdftoppm','-r','72','-gray','-png','-singlefile',str(roots['cli']/name)])
                              for name in ('traced-'+geometry+'.pdf',geometry+'-target.pdf'))
                assert before==after,geometry
            # Check where the ink landed with Poppler, independently of the
            # PDFium renderer used by compress. Box metadata alone misses this.
            lossless=responses['traced-lossless.pdf']
            assert lossless['result']['mode']=='lossless' and not lossless['result']['targetMet'],lossless
            assert set(lossless['result']['techniques']).isdisjoint({'jpeg-recompress','image-downsample','pageRasterization','layeredRasterization'}),lossless
            assert 'SIZE_TARGET_UNMET' in {w['code'] for w in lossless['warnings']},lossless
            assert 'PAGE_RASTERIZED' not in {w['code'] for w in lossless['warnings']},lossless
            for root in roots.values():
                assert digest(root/'traced-lossless.pdf')==lossless['result']['sha256']
                assert subprocess.check_output(['pdfimages','-list',str(root/'traced-lossless.pdf')]).count(b'\n')==2
            for page in ('1','2'):
                bounds=[]
                for name in ('traced.pdf','traced-target.pdf'):
                    png=subprocess.check_output(['pdftoppm','-f',page,'-l',page,'-r','72','-gray','-png','-singlefile',str(roots['cli']/name)])
                    with Image.open(io.BytesIO(png)) as image:
                        bounds.append(image.point(lambda x:255 if x<128 else 0).getbbox())
                before,after=bounds
                assert before and after and all(abs(a-b)<=10 for a,b in zip(before,after)),(page,before,after)
            # The mixed page's photo, live text, link and line art survive;
            # only the isolated traced page was rebuilt.
            if not routine:
                mixed=responses['mixed-target.pdf']['result']
                assert mixed['pageCount']==2 and 'pageRasterization' in mixed['techniques'],mixed
                mw=[w['code'] for w in responses['mixed-target.pdf']['warnings']]
                assert 'PAGE_RASTERIZED' in mw and 'PAGE_RASTERIZATION_SKIPPED' in mw and 'SIZE_TARGET_UNMET' in mw,mw
                mi=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'mixed-target.pdf'}})]))
                assert mi['result']['pages'][1]['annotationCount']==1,(mi['result'])
                text_r=json.loads(subprocess.check_output([str(BIN),'extract-text','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'mixed-target.pdf'},'pages':[2]})]))
                assert 'LIVE-TEXT-ANCHOR' in text_r['result']['pages'][0]['text'],text_r
            # Tagged structure is protected: rasterize bails and the document
            # is preserved.
            tagged=responses['tagged-target.pdf']['result']
            assert 'pageRasterization' not in tagged['techniques'],tagged
            ti2=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'tagged-target.pdf'}})]))
            assert ti2['result']['pageCount']==1
            # A build without the PDFium renderer (e.g. a package that omits
            # the shared library) still explains why page rasterization did
            # not run instead of advertising it.
            env=dict(os.environ);env['ANPDF_PDFIUM_LIB']='/nonexistent/libpdfium.so'
            norend=subprocess.run([str(BIN),'compress','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'traced.pdf'},'output':{'path':'traced-norend.pdf'},'maxOutputBytes':50000})],capture_output=True,text=True,env=env)
            assert norend.returncode==0,(norend.returncode,norend.stderr)
            nr=json.loads(norend.stdout)
            assert nr['result']['targetMet'] is False and 'pageRasterization' not in nr['result']['techniques'],nr
            limited=[w for w in nr['warnings'] if w['code']=='IMAGE_RESAMPLE_LIMITED']
            assert limited and 'no PDFium renderer' in limited[0]['message'],nr['warnings']
        for root in roots.values():
            assert not (root/'resampled-err.pdf').exists()
            if not routine or root==roots['cli']:assert digest(root/'resampled.pdf')!=digest(root/'oversampled.pdf')
        for root in roots.values():
            assert not (root/'split-rollback.pdf').exists()
            assert all(not (root/name).exists() for name in ['short-reorder.pdf','zero-reorder.pdf','range-reorder.pdf','dupe-reorder.pdf'])
        # A deadline spent mid-descent still publishes the smallest achieved
        # bytes with SIZE_TARGET_UNMET instead of failing with TIMEOUT.
        # The outcome holds whether the descent finishes at the floor or is
        # cut short, so a tiny target makes it deterministic on any host.
        env=dict(os.environ,ANPDF_JOB_DEADLINE_MS='2000')
        slow=subprocess.run([str(BIN),'compress','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'oversampled.pdf'},'output':{'path':'deadline-best.pdf'},'maxOutputBytes':1000})],capture_output=True,text=True,env=env)
        assert slow.returncode==0,(slow.returncode,slow.stderr,slow.stdout)
        sb=json.loads(slow.stdout)
        assert sb['result']['targetMet'] is False and any(w['code']=='SIZE_TARGET_UNMET' for w in sb['warnings']) and (roots['cli']/'deadline-best.pdf').exists(),sb
        # Verify enriched inspectPdf metadata, page geometry, rotation, and action signals.
        mixed_inspect=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'mixed.pdf'}})]))['result']
        assert mixed_inspect['pdfVersion']=='1.7' and mixed_inspect['tagged'] is False and mixed_inspect['actions']=='absent' and mixed_inspect['hasOutline'] is False and mixed_inspect['outline']==[] and mixed_inspect['hasAttachments'] is False and mixed_inspect['metadata']=={}
        assert mixed_inspect['pages']==[{'pageNumber':1,'rotation':0,'widthPoints':300.0,'heightPoints':200.0,'annotationCount':0,'fontCount':1,'imageCount':0},{'pageNumber':2,'rotation':90,'widthPoints':310.0,'heightPoints':200.0,'annotationCount':0,'fontCount':1,'imageCount':0}]
        action_inspect=json.loads(subprocess.check_output([str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'action.pdf'}})]))['result']
        assert action_inspect['actions']=='present'
        # A version-reporting wrapper still delegates every PDF command to real qpdf.
        version_wrapper=base/'version-qpdf'
        version_wrapper.write_text('#!/usr/bin/python3\nimport os,sys\nif sys.argv[1:]==["--version"]: print("qpdf version 12.4.10")\nelse: os.execv('+repr(str(QPDF))+', ['+repr(str(QPDF))+']+sys.argv[1:])\n');version_wrapper.chmod(0o700)
        env=dict(os.environ);env['ANPDF_QPDF_EXACT']='0'
        args=[str(BIN),'merge','--root',str(roots['cli']),'--qpdf',str(version_wrapper),'--request-json',json.dumps({'inputs':[{'path':'one.pdf'},{'path':'three.pdf'}],'output':{'path':'version-output.pdf'}})]
        r=subprocess.run(args,capture_output=True,text=True,env=env);assert r.returncode==0,r.stderr
        assert len([w for w in json.loads(r.stdout)['warnings'] if w['code']=='BACKEND_VERSION_UNTESTED'])==1
        (roots['cli']/'version-output.pdf').unlink()
        for strict_args,strict_env in [(args+['--qpdf-exact'],env),(args,dict(env,ANPDF_QPDF_EXACT='1'))]:
            r=subprocess.run(strict_args,capture_output=True,text=True,env=strict_env)
            assert r.returncode==8 and json.loads(r.stderr)['error']['code']=='BACKEND_UNAVAILABLE',r
        # Verify CLI help/version/completions and trusted-PATH qpdf auto-discovery.
        for args in [['--help'],['-h'],['help'],['split','--help'],['completions','--help'],['completions','bash'],['completions','zsh'],['completions','fish'],['--version'],['-V'],['version']]:
            r=subprocess.run([str(BIN),*args],capture_output=True,text=True);assert r.returncode==0 and r.stdout and not r.stderr,(args,r)
        if not any(pathlib.Path(p).exists() for p in ['/opt/qpdf/bin/qpdf','/usr/bin/qpdf','/opt/homebrew/bin/qpdf','/usr/local/bin/qpdf']):
            env=dict(os.environ);env.pop('ANPDF_QPDF',None);env['PATH']=f"{QPDF.parent}:/usr/bin:/bin"
            r=subprocess.run([str(BIN),'inspect','--root',str(roots['cli']),'--request-json',json.dumps({'input':{'path':'one.pdf'}})],capture_output=True,text=True,env=env)
            assert r.returncode==0 and json.loads(r.stdout)['result']['pageCount']==1,r.stderr
        progress('surface-controls')
        # Surface controls: request files, stdin, dry-run, invalid flags and malformed JSON.
        req={'input':{'path':'three.pdf'},'pages':[1],'output':{'path':'dry.pdf'}}
        result=subprocess.run([str(BIN),'extract','--root',str(roots['cli']),'--dry-run'],input=json.dumps(req),text=True,capture_output=True);assert result.returncode==0 and json.loads(result.stdout)['dryRun'];assert not (roots['cli']/'dry.pdf').exists()
        req={'input':{'path':'three.pdf'},'pages':[1,2],'output':{'path':'dry-reorder.pdf'}}
        result=subprocess.run([str(BIN),'reorder','--root',str(roots['cli']),'--dry-run'],input=json.dumps(req),text=True,capture_output=True);assert result.returncode==0 and json.loads(result.stdout)['dryRun'];assert not (roots['cli']/'dry-reorder.pdf').exists()
        sreq={'input':{'path':'three.pdf'},'parts':[{'pages':[1],'output':{'path':'dry-1.pdf'}},{'pages':[2,3],'output':{'path':'dry-2.pdf'}}]}
        result=subprocess.run([str(BIN),'split','--root',str(roots['cli']),'--dry-run'],input=json.dumps(sreq),text=True,capture_output=True);assert result.returncode==0 and json.loads(result.stdout)['dryRun'];assert not (roots['cli']/'dry-1.pdf').exists() and not (roots['cli']/'dry-2.pdf').exists()
        for args in [['inspect','--bogus'],['inspect','--request-json','{'],['completions'],['completions','bogus'],['fill-forms']]:
            r=subprocess.run([str(BIN),*args],capture_output=True,text=True);assert r.returncode and not r.stdout;json.loads(r.stderr)
        # Positional shorthand builds the same request envelopes as --request-json.
        def sh(args,**kw):return subprocess.run([str(BIN),*args],capture_output=True,text=True,**kw)
        a=json.loads(sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'one.pdf']).stdout)
        b=json.loads(sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--request-json',json.dumps({'input':{'path':'one.pdf'}})]).stdout)
        assert a==b,(a,b)
        r=sh(['merge','--root',str(roots['cli']),'--qpdf',str(QPDF),'one.pdf','three.pdf','shorthand-merged.pdf']);assert r.returncode==0 and json.loads(r.stdout)['result']['path']=='shorthand-merged.pdf',r.stderr
        r=sh(['extract','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','1-2','-o','shorthand-sub.pdf']);assert r.returncode==0 and json.loads(r.stdout)['result']['pageCount']==2,r.stderr
        r=sh(['split','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','sh-a.pdf=1','sh-b.pdf=2-3']);assert r.returncode==0 and len(json.loads(r.stdout)['result']['outputs'])==2,r.stderr
        r=sh(['remove-pages','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','2','-o','sh-trim.pdf']);assert r.returncode==0 and json.loads(r.stdout)['result']['pageCount']==2,r.stderr
        r=sh(['reorder','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','3,1,2','-o','sh-reordered.pdf']);assert r.returncode==0 and json.loads(r.stdout)['result']['pageCount']==3,r.stderr
        text=subprocess.check_output(['pdftotext',str(roots['cli']/'sh-reordered.pdf'),'-']).decode();assert [text.index(x) for x in ['PAGE-C','PAGE-A','PAGE-B']]==sorted(text.index(x) for x in ['PAGE-C','PAGE-A','PAGE-B']),text
        r=sh(['compress','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf']);assert r.returncode==0 and json.loads(r.stdout)['result']['path']=='three-compressed.pdf',r.stderr
        r=sh(['extract-text','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','1']);assert (r.returncode==0)==bool(pdfium) and (r.returncode==0 or json.loads(r.stderr)['error']['code']=='BACKEND_UNAVAILABLE'),r
        r=sh(['render-page','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','1','-o','sh-page.png']);assert (r.returncode==0)==bool(pdfium) and (r.returncode==0 or json.loads(r.stderr)['error']['code']=='BACKEND_UNAVAILABLE'),r
        for args in [['inspect','a.pdf','b.pdf'],['inspect','one.pdf','--request-json','{}'],['compress','one.pdf','x.pdf','-o','y.pdf'],['compress','--mode','lossy'],['merge','one.pdf','three.pdf'],['extract','three.pdf','1','x.pdf','-o','y.pdf'],['serve'],['inspect','one.pdf','--engine','qpdf']]:
            r=sh(args);assert r.returncode and not r.stdout and json.loads(r.stderr)['error']['code']=='INVALID_REQUEST',(args,r.returncode,r.stderr)
        r=sh(['fill-forms']);assert r.returncode==6 and json.loads(r.stderr)['error']['code']=='UNSUPPORTED_OPERATION',r
        # Error envelopes name the failing flag, field or file (piped stderr).
        r=sh(['compress','--mode']);assert '--mode expects a value' in r.stderr,r.stderr
        r=sh(['extract','three.pdf','abc','-o','x.pdf']);assert "invalid pages 'abc'" in r.stderr,r.stderr
        r=sh(['extract','three.pdf','1-2','--pages','3']);assert 'pages given both' in r.stderr,r.stderr
        r=sh(['serve']);assert '--token-file' in r.stderr,r.stderr
        r=sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'missing.pdf']);assert "input 'missing.pdf'" in r.stderr,r.stderr
        r=sh(['inspect','--root',str(roots['cli']),'--request-json',json.dumps({'input':{'path':1}})]);assert '/input/path' in r.stderr,r.stderr
        r=sh(['bogus']);assert "unknown command 'bogus'" in r.stderr,r.stderr
        # Secret channels: --request-json never carries literal passwords
        # (argv is machine-readable), and the error never echoes them back.
        sentinel='sentinel-secret-value-7f3a'
        r=sh(['encrypt','--root',str(roots['cli']),'--request-json',json.dumps({'input':{'path':'one.pdf'},'password':sentinel,'output':{'path':'z.pdf'}})])
        assert r.returncode and 'cannot carry' in r.stderr and sentinel not in r.stderr and sentinel not in r.stdout,r.stderr
        r=sh(['decrypt','--root',str(roots['cli']),'--request-json',json.dumps({'input':{'path':'locked.pdf'},'password':sentinel,'output':{'path':'z.pdf'}})])
        assert r.returncode and 'cannot carry' in r.stderr and sentinel not in r.stderr,r.stderr
        r=sh(['compress','--root',str(roots['cli']),'--request-json',json.dumps({'input':{'path':'one.pdf'},'password':sentinel,'output':{'path':'z.pdf'}})])
        assert r.returncode and 'cannot carry' in r.stderr,r.stderr
        # --password-file requires owner-only permissions and round-trips.
        secret=roots['cli']/'secret-file';secret.write_text('synthetic-user-secret\n')
        secret.chmod(0o644)
        r=sh(['encrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'one.pdf','locked-cli.pdf','--password-file',str(secret)])
        assert r.returncode and 'chmod 600' in r.stderr,r.stderr
        secret.chmod(0o600)
        r=sh(['encrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'one.pdf','locked-cli.pdf','--password-file',str(secret)])
        assert r.returncode==0,(r.returncode,r.stderr)
        r=sh(['decrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'locked-cli.pdf','opened-cli.pdf','--password-file',str(secret)])
        assert r.returncode==0,(r.returncode,r.stderr)
        secret.write_text('not-the-password\n');r=sh(['decrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'locked-cli.pdf','never-cli.pdf','--password-file',str(secret)])
        assert r.returncode and json.loads(r.stderr)['error']['code']=='INVALID_PASSWORD',r.stderr
        # Piped stdin carries secrets without argv or files.
        r=sh(['encrypt','--root',str(roots['cli']),'--qpdf',str(QPDF)],input=json.dumps({'input':{'path':'one.pdf'},'password':'synthetic-user-secret','output':{'path':'locked-stdin.pdf'}}))
        assert r.returncode==0,(r.returncode,r.stderr)
        r=sh(['decrypt','--root',str(roots['cli']),'--qpdf',str(QPDF)],input=json.dumps({'input':{'path':'locked-stdin.pdf'},'password':'synthetic-user-secret','output':{'path':'opened-stdin.pdf'}}))
        assert r.returncode==0,(r.returncode,r.stderr)
        for secret_cmd,secret_payload in [
            ('inspect',{'input':{'path':'locked-read.pdf'},'password':sentinel}),
            ('extract-text',{'input':{'path':'locked-read.pdf'},'pages':[1],'password':sentinel}),
            ('render-page',{'input':{'path':'locked-read.pdf'},'page':1,'password':sentinel,'output':{'path':'z.png'}}),
        ]:
            r=sh([secret_cmd,'--root',str(roots['cli']),'--request-json',json.dumps(secret_payload)])
            assert r.returncode and 'cannot carry' in r.stderr and sentinel not in r.stderr and sentinel not in r.stdout,(secret_cmd,r.stderr)
        # Password flags on structural writers are rejected; read-only commands
        # accept --password-file; combining password file + request field conflicts.
        r=sh(['merge','--root',str(roots['cli']),'one.pdf','three.pdf','m.pdf','--password-file',str(secret)])
        assert r.returncode and 'only valid for inspect, extract-text, render-page, encrypt and decrypt' in r.stderr,r.stderr
        r=sh(['compress','--root',str(roots['cli']),'one.pdf','--prompt-password'])
        assert r.returncode and 'only valid for inspect, extract-text, render-page, encrypt and decrypt' in r.stderr,r.stderr
        secret.write_text('read-user-secret\n')
        r=sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'locked-read.pdf','--password-file',str(secret)])
        assert r.returncode==0 and json.loads(r.stdout)['result']['encrypted'] is True,r.stderr
        if pdfium:
            r=sh(['extract-text','--root',str(roots['cli']),'--qpdf',str(QPDF),'locked-read.pdf','1','--password-file',str(secret)])
            assert r.returncode==0 and 'LOCKED-PAGE-ONE' in json.loads(r.stdout)['result']['pages'][0]['text'],r.stderr
            r=sh(['render-page','--root',str(roots['cli']),'--qpdf',str(QPDF),'annot-vs-form.pdf','1','-o','sh-avf-crop.png','--dpi','72','--include-annotations','--crop','20,30,100,110'])
            assert r.returncode==0 and (json.loads(r.stdout)['result']['width'],json.loads(r.stdout)['result']['height'])==(80,80),r.stderr
        secret.write_text('synthetic-user-secret\n')
        r=sh(['decrypt','--root',str(roots['cli']),'--password-file',str(secret)],input=json.dumps({'input':{'path':'locked-cli.pdf'},'password':'x','output':{'path':'z.pdf'}}))
        assert r.returncode and 'given twice' in r.stderr,r.stderr
        # An empty open password warns it provides no confidentiality.
        r=sh(['encrypt','--root',str(roots['cli']),'--qpdf',str(QPDF)],input=json.dumps({'input':{'path':'one.pdf'},'password':'','output':{'path':'owner-only-cli.pdf'}}))
        assert r.returncode==0 and any(w['code']=='EMPTY_OPEN_PASSWORD' for w in json.loads(r.stdout)['warnings']),(r.returncode,r.stderr,r.stdout)
        # --owner-password-file does not apply to decrypt.
        r=sh(['decrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'locked-cli.pdf','z.pdf','--owner-password-file',str(secret)])
        assert r.returncode and 'encrypt only' in r.stderr,r.stderr
        # A zero-byte secret file supplies nothing and is refused; a lone
        # newline supplies an intentionally empty password.
        secret.write_bytes(b'')
        r=sh(['encrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'one.pdf','empty-file.pdf','--password-file',str(secret)])
        assert r.returncode and 'is empty' in r.stderr,r.stderr
        secret.write_bytes(b'\n')
        r=sh(['encrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'one.pdf','empty-pw-cli.pdf','--password-file',str(secret)])
        assert r.returncode==0,(r.returncode,r.stderr)
        r=sh(['decrypt','--root',str(roots['cli']),'--qpdf',str(QPDF),'empty-pw-cli.pdf','empty-pw-open.pdf','--password-file',str(secret)])
        assert r.returncode==0,(r.returncode,r.stderr)
        # An omitted password on a non-terminal errors instead of blocking
        # — distinct from an intentionally empty one.
        r=sh(['decrypt','--root',str(roots['cli']),'--qpdf',str(QPDF)],input=json.dumps({'input':{'path':'locked-cli.pdf'},'output':{'path':'np.pdf'}}),start_new_session=True)
        assert r.returncode and 'hidden prompt' in r.stderr,r.stderr
        r=sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--prompt-password','locked-read.pdf'],start_new_session=True)
        assert r.returncode and 'hidden prompt' in r.stderr,r.stderr
        secret.write_text('synthetic-user-secret\n')
        # --pages as a flag builds the same request as the positional spec.
        a=sh(['extract','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','--pages','1-2','-o','flag-sub.pdf']);b=sh(['extract','--root',str(roots['cli']),'--qpdf',str(QPDF),'three.pdf','1-2','-o','flag-sub2.pdf']);assert a.returncode==0 and b.returncode==0 and json.loads(a.stdout)['result']['pageCount']==2,(a.stderr,b.stderr)
        # Absolute and ~ shorthand paths adapt the workspace root.
        with tempfile.TemporaryDirectory() as ad:
            ad=pathlib.Path(ad).resolve();(ad/'outside.pdf').write_bytes((roots['cli']/'one.pdf').read_bytes())
            with tempfile.TemporaryDirectory() as other:
                r=sh(['compress',str(ad/'outside.pdf')],cwd=other);assert r.returncode==0 and json.loads(r.stdout)['result']['path']=='outside-compressed.pdf',r.stderr
                assert (ad/'outside-compressed.pdf').exists()
                # Explicit --root pins the sandbox; an absolute path outside it is refused.
                r=sh(['inspect','--root',str(other),str(ad/'outside.pdf')]);assert r.returncode==2 and 'outside the workspace root' in r.stderr,r.stderr
        # Non-UTF-8 argv fails cleanly instead of panicking.
        r=subprocess.run([str(BIN),'inspect',os.fsdecode(b'bad-\xff.pdf')],capture_output=True);assert r.returncode==2 and b'UTF-8' in r.stderr,(r.returncode,r.stderr)
        pid,fd=pty.fork()
        if pid==0:os.execv(str(BIN),[str(BIN),'inspect']);os._exit(127)
        out=b'';deadline=time.time()+10
        while time.time()<deadline:
            done,_=os.waitpid(pid,os.WNOHANG)
            if done:break
            try:chunk=os.read(fd,4096)
            except OSError:break
            if not chunk:break
            out+=chunk
        else:
            os.kill(pid,9);os.waitpid(pid,0);raise AssertionError('anpdf inspect blocked on terminal stdin')
        if not done:os.waitpid(pid,0)
        assert b'USAGE' in out and b'anpdf inspect' in out,out
        os.close(fd)
        # Terminal human summary for scan-only and outline-rich PDFs, plus
        # echo-disabled --prompt-password on a controlling PTY.
        def run_pty(argv, feed=None):
            pid,mfd=pty.fork()
            if pid==0:os.execv(str(BIN),[str(BIN),*argv]);os._exit(127)
            buf=b'';fed=False;end=time.time()+10
            try:
                while time.time()<end:
                    if feed and not fed and b'Password:' in buf:
                        os.write(mfd,feed);fed=True
                    done,st=os.waitpid(pid,os.WNOHANG)
                    try:
                        chunk=os.read(mfd,4096)
                        if chunk:buf+=chunk;continue
                    except OSError:
                        pass
                    if done:return os.waitstatus_to_exitcode(st),buf
                    time.sleep(.02)
                os.kill(pid,9);os.waitpid(pid,0);raise AssertionError(f'PTY timeout for {argv}: {buf!r}')
            finally:
                os.close(mfd)
        code,tty_scan=run_pty(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'scan-only.pdf'])
        assert code==0 and b'scan hint:' in tty_scan and b'without font resources' in tty_scan,tty_scan
        code,tty_outline=run_pty(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'outline-rich.pdf'])
        assert code==0 and b'outline (4)' in tty_outline and b'keywords: ax, outline, metadata' in tty_outline and b'Chapter 1 (p. 1)' in tty_outline and b'    Section 1.1 (p. 2)' in tty_outline,tty_outline
        code,tty_pw=run_pty(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--prompt-password','locked-read.pdf'],feed=b'read-user-secret\n')
        assert code==0 and b'Password:' in tty_pw and b'read-user-secret' not in tty_pw and b'encrypted' in tty_pw and b'Chapter 1 (p. 1)' in tty_pw,tty_pw
        def check_prompt_signal_restores_echo(sig_name):
            import re
            mfd,sfd=pty.openpty()
            try:
                def pty_lflag():
                    try:
                        return termios.tcgetattr(sfd)[3]
                    except termios.error:
                        return termios.tcgetattr(mfd)[3]
                attrs=termios.tcgetattr(sfd)
                attrs[3]|=termios.ECHO|termios.ISIG|termios.ICANON
                termios.tcsetattr(sfd,termios.TCSANOW,attrs)
                wrapper=(
                    "import os,signal,subprocess,sys,termios;"
                    "signal.signal(signal.SIGINT,signal.SIG_IGN);"
                    "p=subprocess.Popen(sys.argv[1:],preexec_fn=lambda:signal.signal(signal.SIGINT,signal.SIG_DFL));"
                    "os.write(1,f'CHILD={p.pid}\\n'.encode());"
                    "rc=p.wait();"
                    "echo=1 if (termios.tcgetattr(0)[3]&termios.ECHO) else 0;"
                    "os.write(1,f'\\nRC={rc} ECHO={echo}\\n'.encode());"
                    "line=sys.stdin.readline();"
                    "os.write(1,f'NEXT={line!r}\\n'.encode())"
                )
                def child_tty():
                    os.setsid()
                    fcntl.ioctl(0,termios.TIOCSCTTY,0)
                proc=subprocess.Popen(
                    [sys.executable,'-c',wrapper,str(BIN),'inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'--prompt-password','locked-read.pdf'],
                    stdin=sfd,stdout=sfd,stderr=sfd,preexec_fn=child_tty,close_fds=True,
                )
                buf=b'';deadline=time.time()+10;signaled=False;fed_next=False;child_pid=None
                while time.time()<deadline:
                    rlist,_,_=select.select([mfd],[],[],0.05)
                    if rlist:
                        try:
                            chunk=os.read(mfd,4096)
                        except OSError:
                            chunk=b''
                        if chunk:buf+=chunk
                    if child_pid is None:
                        m=re.search(rb'CHILD=(\d+)',buf)
                        if m:child_pid=int(m.group(1))
                    if not signaled and child_pid is not None and b'Password:' in buf:
                        assert (pty_lflag()&termios.ECHO)==0,(sig_name,pty_lflag(),buf)
                        os.write(mfd,b'partial-secret-before-cancel')
                        time.sleep(0.05)
                        if sig_name=='SIGINT':
                            os.write(mfd,b'\x03')
                        else:
                            os.kill(child_pid,signal.SIGTERM)
                        signaled=True
                    expected_rc=128+(signal.SIGINT if sig_name=='SIGINT' else signal.SIGTERM)
                    if signaled and not fed_next and f'RC={expected_rc} ECHO=1'.encode() in buf:
                        os.write(mfd,b'clean-next-line\n')
                        fed_next=True
                    if fed_next and proc.poll() is not None:
                        break
                assert signaled and fed_next,(sig_name,buf)
                wrap_rc=proc.wait(timeout=5)
                while select.select([mfd],[],[],0.05)[0]:
                    try:
                        chunk=os.read(mfd,4096)
                    except OSError:
                        break
                    if not chunk:break
                    buf+=chunk
                assert wrap_rc==0,(sig_name,wrap_rc,buf)
                assert b'TIMEOUT' in buf,(sig_name,buf)
                assert b'partial-secret-before-cancel' not in buf,(sig_name,buf)
                assert b"NEXT='clean-next-line\\n'" in buf,(sig_name,buf)
            finally:
                os.close(mfd);os.close(sfd)
        check_prompt_signal_restores_echo('SIGINT')
        check_prompt_signal_restores_echo('SIGTERM')
        # Broad 2,000-bookmark PDF with a shared 20 KiB destination array:
        # omitting qpdf's `pages` key avoids multi-10MB per-page outline
        # duplication while bounding evidence hashing on oversized targets.
        broad_pdf=roots['cli']/'broad-shared-dest.pdf'
        big_str='x'*20480
        objs=[
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>\nendobj\n",
            b"2 0 obj\n<< /Type /Pages /Kids [ 3 0 R ] /Count 1 >>\nendobj\n",
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 200 200 ] >>\nendobj\n",
            f"4 0 obj\n[ 3 0 R /Fit ({big_str}) ]\nendobj\n".encode(),
            b"5 0 obj\n<< /Type /Outlines /First 6 0 R /Last 2005 0 R /Count 2000 >>\nendobj\n",
        ]
        for i in range(2000):
            oid=6+i
            nxt=f" /Next {oid+1} 0 R" if i<1999 else ""
            prv=f" /Prev {oid-1} 0 R" if i>0 else ""
            objs.append(f"{oid} 0 obj\n<< /Title (Item {i}) /Parent 5 0 R{prv}{nxt} /Dest 4 0 R >>\nendobj\n".encode())
        raw=bytearray(b"%PDF-1.7\n");offs=[0]
        for o in objs:offs.append(len(raw));raw.extend(o)
        xr=len(raw);raw.extend(f"xref\n0 {len(offs)}\n0000000000 65535 f \n".encode())
        for off in offs[1:]:raw.extend(f"{off:010d} 00000 n \n".encode())
        raw.extend(f"trailer\n<< /Size {len(offs)} /Root 1 0 R >>\nstartxref\n{xr}\n%%EOF\n".encode())
        broad_pdf.write_bytes(bytes(raw))
        try:
            r=sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF),'broad-shared-dest.pdf'])
            assert r.returncode==0,r.stderr
            br=json.loads(r.stdout)['result']
            assert len(br['outline'])==1000 and br.get('outlineTruncated') is True,(len(br['outline']),br.get('outlineTruncated'))
            assert 'bookmarks' not in br['preservationEvidence'],br['preservationEvidence']
        finally:
            broad_pdf.unlink(missing_ok=True)
        r=sh(['inspect','--root',str(roots['cli']),'--qpdf',str(QPDF)],input=json.dumps({'input':{'path':'one.pdf'}})+'\n');assert r.returncode==0 and json.loads(r.stdout)['result']['pageCount']==1,r.stderr
        mcp_send(mcp,{'jsonrpc':'2.0','id':100,'method':'tools/call','params':{'name':'fillForms','arguments':{}}});assert mcp_read(mcp)['error']['code']==-32602

        progress('race-tests')
        # Deterministic in-flight filesystem races: the delayed structural
        # backend opens a window after staging but before publication.
        for case,mutate,expected in [
            ('input-mutation',lambda r:(r/'three.pdf').write_bytes((r/'three.pdf').read_bytes()+b'race-mutation'),'INPUT_CHANGED'),
            ('output-creation',lambda r:(r/'raced-output.pdf').write_bytes(b'attacker'),'OUTPUT_EXISTS'),
            ('output-symlink',lambda r:((r/'victim.pdf').write_bytes(b'victim'),(r/'raced-output.pdf').symlink_to('victim.pdf')),'ACCESS_DENIED'),
        ]:
            race=base/('race-'+case);race.mkdir();(race/'three.pdf').write_bytes(gen.pdf(['RACE-A','RACE-B','RACE-C']))
            wrapper=race/'qpdf-delayed';write_delayed_qpdf(wrapper,QPDF,race/'qpdf-log.jsonl')
            req={'input':{'path':'three.pdf'},'pages':[1],'output':{'path':'raced-output.pdf'}}
            error=race_cli(race,BIN,wrapper,req,lambda r=race,m=mutate:m(r),expected)
            assert error['code']==expected
            if case=='output-creation':assert (race/'raced-output.pdf').read_bytes()==b'attacker'
            if case=='output-symlink':assert (race/'victim.pdf').read_bytes()==b'victim' and (race/'raced-output.pdf').is_symlink()

        progress('mcp-cancel-tests')
        # MCP cancellation reaches the active worker; EOF cancels active work
        # during shutdown. Both leave no output and no backend process behind.
        def cancel_mcp_run(eof=False):
            root=base/('mcp-eof-cancel' if eof else 'mcp-notify-cancel');root.mkdir(exist_ok=True)
            (root/'three.pdf').write_bytes(gen.pdf(['CANCEL-A','CANCEL-B','CANCEL-C']))
            wrapper=root/'qpdf-delayed';write_delayed_qpdf(wrapper,QPDF,root/'qpdf-log.jsonl')
            proc=subprocess.Popen([str(BIN),'mcp','--root',str(root),'--qpdf',str(wrapper)],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
            try:
                mcp_send(proc,{'jsonrpc':'2.0','id':1,'method':'initialize','params':{'protocolVersion':'2025-11-25','capabilities':{},'clientInfo':{'name':'cancel-test','version':'1'}}});assert mcp_read(proc)['result']['protocolVersion']=='2025-11-25'
                mcp_send(proc,{'jsonrpc':'2.0','method':'notifications/initialized'})
                req={'input':{'path':'three.pdf'},'pages':[1],'output':{'path':'cancelled.pdf'}}
                mcp_send(proc,{'jsonrpc':'2.0','id':9,'method':'tools/call','params':{'name':'extractPdf','arguments':req}})
                rows=wait_qpdf_log(root/'qpdf-log.jsonl')
                if eof:
                    proc.stdin.close()
                    proc.wait(timeout=15)
                    assert proc.returncode==0 and not proc.stderr.read(),'MCP EOF shutdown stderr leakage'
                else:
                    mcp_send(proc,{'jsonrpc':'2.0','method':'notifications/cancelled','params':{'requestId':9}})
                    response=mcp_read(proc)
                    assert response['id']==9 and response['result']['isError'],response
                    assert json.loads(response['result']['content'][0]['text'])['error']['code']=='TIMEOUT',response
                    mcp_send(proc,{'jsonrpc':'2.0','id':10,'method':'ping'});assert mcp_read(proc)['id']==10
                    proc.stdin.close();proc.wait(timeout=10);assert proc.returncode==0 and not proc.stderr.read()
                deadline=time.time()+5
                while time.time()<deadline and any(pid_alive(row['pid']) for row in rows):time.sleep(.05)
                assert not any(pid_alive(row['pid']) for row in rows),rows
                assert not (root/'cancelled.pdf').exists()
            finally:
                if proc.poll() is None:
                    proc.kill();proc.wait(timeout=5)
        cancel_mcp_run(False);cancel_mcp_run(True)

        progress('http-disconnect-test')
        # A raw HTTP client reset during backend execution cancels the worker,
        # publishes nothing, preserves input bytes, and leaves the server healthy.
        root=base/'http-disconnect';root.mkdir();(root/'three.pdf').write_bytes(gen.pdf(['HTTP-A','HTTP-B','HTTP-C']))
        wrapper=root/'qpdf-delayed';write_delayed_qpdf(wrapper,QPDF,root/'qpdf-log.jsonl')
        disconnect_token_file=root/'credential';disconnect_token_file.write_text(token);disconnect_token_file.chmod(0o600)
        with socket.socket() as unused:unused.bind(('127.0.0.1',0));disconnect_port=unused.getsockname()[1]
        disconnect_server=subprocess.Popen([str(BIN),'serve','--root',str(root),'--qpdf',str(wrapper),'--port',str(disconnect_port),'--token-file',str(disconnect_token_file)],stdout=subprocess.PIPE,stderr=subprocess.PIPE)
        try:
            for _ in range(100):
                try:http(disconnect_port,token,'/v1/operations');break
                except (OSError,urllib.error.URLError):time.sleep(.05)
            else:raise AssertionError('disconnect-test HTTP server did not start')
            before=digest(root/'three.pdf')
            req={'input':{'path':'three.pdf'},'pages':[1],'output':{'path':'disconnected.pdf'}}
            body=json.dumps(req).encode()
            raw=socket.create_connection(('127.0.0.1',disconnect_port),timeout=5)
            raw.sendall(b'POST /v1/extract HTTP/1.1\r\nHost: 127.0.0.1:'+str(disconnect_port).encode()+b'\r\nAuthorization: Bearer '+token.encode()+b'\r\nContent-Type: application/json\r\nContent-Length: '+str(len(body)).encode()+b'\r\nConnection: close\r\n\r\n'+body)
            rows=wait_qpdf_log(root/'qpdf-log.jsonl')
            raw.setsockopt(socket.SOL_SOCKET,socket.SO_LINGER,struct.pack('ii',1,0));raw.close()
            deadline=time.time()+5
            while time.time()<deadline and any(pid_alive(row['pid']) for row in rows):time.sleep(.05)
            assert not any(pid_alive(row['pid']) for row in rows),rows
            time.sleep(.2)
            assert not (root/'disconnected.pdf').exists(),'HTTP disconnect published output'
            assert digest(root/'three.pdf')==before
            assert http(disconnect_port,token,'/v1/operations')[0]==200
        finally:
            disconnect_server.terminate();disconnect_server.wait(timeout=10)
        print(json.dumps({'crossSurfaceCases':len(corpus)-len(cli_only),'cliOnlyCases':len(cli_only),'surfaces':3,'inputPreservation':'passed','pageOrder':'Poppler text verified','httpPolicy':'passed','mcpLifecycle':'passed','transportCancellation':'passed','filesystemRaces':'passed'}))
    finally:
        mcp.stdin.close();mcp.wait(timeout=10);assert not mcp.stderr.read(),'MCP stderr leakage'
        server.terminate();server.wait(timeout=10);assert not server.stdout.read(),'HTTP stdout leakage'
if __name__=='__main__':
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--routine',action='store_true',help='Run the reduced bundled-PDFium CI corpus')
    run(routine=parser.parse_args().routine)

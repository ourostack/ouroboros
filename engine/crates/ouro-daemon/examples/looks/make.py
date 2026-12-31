from PIL import Image, ImageDraw, ImageFont
import wave, math, struct
F="/System/Library/Fonts/Supplemental/Arial.ttf"; B="/System/Library/Fonts/Supplemental/Arial Bold.ttf"
def f(s,b=False): return ImageFont.truetype(B if b else F,s)
def new(w,h,c="white"): 
    i=Image.new("RGB",(w,h),c); return i,ImageDraw.Draw(i)
def ctr(d,x,y,t,s,c="black",b=False): d.text((x,y),t,font=f(s,b),fill=c,anchor="mm")
def save(i,n): i.quantize(64).save(n,optimize=True)

def buttons(odd,n):
    i,d=new(600,660)
    for k,name in enumerate(["Web","Android","iPhone"]):
        y=k*220; d.text((24,y+16),name,font=f(18),fill="#777")
        d.rectangle([20,y+44,580,y+204],fill="#f7f4ee")
        d.text((40,y+60),"Soda bread",font=f(24,True),fill="black"); d.text((40,y+94),"Baked this morning, £4",font=f(18),fill="#555")
        if odd and k==0:
            d.rectangle([40,y+136,560,y+184],fill="black"); ctr(d,300,y+160,"Order",20,"white",True)
        else:
            d.rounded_rectangle([40,y+136,150,y+184],24,fill="#2a63d6"); ctr(d,95,y+160,"Order",20,"white",True)
    save(i,n)
buttons(True,"buttons-odd.png"); buttons(False,"buttons.png")

def chart(vals,title,n,grey=None):
    i,d=new(700,420); ctr(d,350,32,title,24,b=True)
    m=max(vals)
    d.line([60,360,670,360],fill="#444",width=2)
    for k,(v,day) in enumerate(zip(vals,"Mon Tue Wed Thu Fri Sat Sun".split())):
        x=80+k*85; h=int(v/m*260)
        if v: d.rectangle([x,360-h,x+55,360],fill="#9a9a9a" if k==grey else "#c9772b"); ctr(d,x+27,360-h-14,str(v),18)
        ctr(d,x+27,382,day,18)
    save(i,n)

chart([38,41,40,44,57,78,63],"Loaves sold last week","chart-odd.png",2)
chart([38,41,40,44,57,78,63],"Loaves sold last week","chart.png")

def boards(n):
    old=[("Sourdough","£5.20"),("Soda bread","£4.00"),("Lemon loaf","£3.80"),("Almond slice","£3.10"),("Cheese scone","£2.40")]
    new_=[("Sourdough","£5.50"),("Soda bread","£4.20"),("Lemon loaf","£4.00"),("Cheese scone","£2.60")]
    i,d=new(820,460,"#ece7dc")
    for x,t,l in [(20,"Old board",old),(420,"New board",new_)]:
        d.text((x+4,12),t,font=f(20),fill="#555"); d.rounded_rectangle([x,42,x+380,440],10,fill="#24332c")
        for k,(a,p) in enumerate(l):
            y=70+k*70; d.text((x+24,y),a,font=f(28),fill="white"); d.text((x+356,y),p,font=f(28),fill="#f4d58a",anchor="ra")
    save(i,n)
boards("boards-odd.png")

def badges(odd,n):
    i,d=new(780,250,"#dddddd")
    for k,name in enumerate(["Nora","Kit","Frank"]):
        x=20+k*250; o=odd and k==1
        d.rounded_rectangle([x,25,x+240,225],14,fill="white")
        if not o:
            d.ellipse([x+85,45,x+155,115],fill="#c98a4b",outline="#8a5524",width=4)
            for q in range(3): d.line([x+102+q*15,60,x+112+q*15,100],fill="#8a5524",width=3)
        ctr(d,x+120,155,name,34,b=True); ctr(d,x+120,195,"Harbor Bakery",18,"#555")
    save(i,n)
badges(True,"badges-odd.png"); badges(False,"badges.png")

def seats(n):
    i,d=new(700,460,"#f4f1ea"); ctr(d,350,30,"Tasting, Thursday 14 January",24,b=True)
    for t in range(6):
        x=130+(t%3)*220; y=150+(t//3)*190
        if t!=4:
            for a in range(4):
                q=a*math.pi/2+math.pi/4; cx=x+72*math.cos(q); cy=y+72*math.sin(q); d.ellipse([cx-13,cy-13,cx+13,cy+13],fill="#5b7f95")
        d.ellipse([x-46,y-46,x+46,y+46],fill="#c98a4b"); ctr(d,x,y,f"Table {t+1}",18,"white",True)
    save(i,n)
seats("seats-odd.png")

import csv
def rota(n,gap):
    w=csv.writer(open(n,"w")); w.writerow(["day","opens","morning","afternoon"])
    for day,m,a in [("Tuesday","Kit","Nora"),("Wednesday","Nora","Frank"),("Thursday","Kit","" if gap else "Nora"),("Friday","Kit","Frank"),("Saturday","Nora","Kit"),("Sunday","Frank","Nora")]: w.writerow([day,"8am to 3pm",m,a])
rota("rota-odd.csv",True); rota("rota.csv",False)

def pdf(lines,n):
    s="BT /F1 24 Tf 60 780 Td 30 TL "+" ".join(f"({l}) Tj T*" for l in lines)+" ET"
    s=s.encode("cp1252"); objs=[b"<< /Type /Catalog /Pages 2 0 R >>",b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
     b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
     b"<< /Length %d >>\nstream\n"%len(s)+s+b"\nendstream",b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"]
    o=b"%PDF-1.4\n"; off=[]
    for k,b in enumerate(objs,1): off.append(len(o)); o+=b"%d 0 obj\n"%k+b+b"\nendobj\n"
    x=len(o); o+=b"xref\n0 6\n0000000000 65535 f \n"+b"".join(b"%010d 00000 n \n"%q for q in off)+b"trailer << /Size 6 /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n"%x
    open(n,"wb").write(o)
P=["Harbor Bakery, prices for January 2027","","Sourdough            £5.50 a loaf","Soda bread           £4.20 a loaf","Lemon loaf           £4.00 a loaf","Seeded rye           £4.80 a loaf","Cheese scone         £2.60 each","","Order at the counter or by phone: 01632 960 144"]
pdf(P,"prices.pdf"); pdf([l.replace("£4.80 a loaf","ask in the shop") for l in P],"prices-odd.pdf")

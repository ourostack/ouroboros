"""Made-up chats in this throwaway Mac's Messages database."""
import os, re, sqlite3, subprocess, time
H=os.path.expanduser("~/Library/Messages"); c=sqlite3.connect(H+"/chat.db",timeout=20)
def ex(q,*a):
    while True:
        try: return c.execute(q,a)
        except sqlite3.OperationalError as e:
            m=re.search(r"no such function: (\S+)",str(e))
            if not m: raise
            c.create_function(m[1],-1,lambda *x:None); print("stood in for",m[1])
def ins(t,**k): return ex(f"insert into {t} ({','.join(k)}) values ({','.join('?'*len(k))})",*k.values()).lastrowid
now=int(time.time())-978307200; n=0
for g,who in (("one","+12025550141"),("two","+12025550142")):
    if ex("select 1 from chat where chat_identifier=?",who).fetchone(): print("already there"); break
    h=ins("handle",id=who,country="us",service="iMessage",uncanonicalized_id=who)
    ch=ins("chat",guid="iMessage;-;"+who,style=45,state=3,chat_identifier=who,service_name="iMessage",account_login="E:owner@example.test")
    ins("chat_handle_join",chat_id=ch,handle_id=h)
    for i,(kind,gone) in enumerate((("text",0),("voice",0),("photo",0),("voice",1),("voice",0))):
        n+=1; t=(now-3600+n*60)*10**9; me=i%2
        m=ins("message",guid=f"MADEUP-{g}-{i}",text=f"made-up words {i} in chat {g}" if kind=="text" else "\ufffc",handle_id=0 if me else h,service="iMessage",account="E:owner@example.test",date=t,date_delivered=t,is_from_me=me,is_sent=me,is_delivered=1,is_finished=1,is_read=1,is_audio_message=int(kind=="voice"),cache_has_attachments=int(kind!="text"))
        ins("chat_message_join",chat_id=ch,message_id=m,message_date=t)
        if kind=="text": continue
        d=f"{H}/Attachments/{n:02x}/{n:02d}/MADEUP-{g}-{i}"; os.makedirs(d,exist_ok=True)
        f=f"{d}/"+("Audio Message.m4a" if kind=="voice" else "IMG_0001.png")
        if not gone:
            if kind=="voice": subprocess.run(["say","--file-format=m4af","--data-format=aac","-o",f,f"made up voice note {i} from chat {g}"],check=False)
            if not os.path.exists(f) or not os.path.getsize(f): open(f,"wb").write(b"made-up bytes "+g.encode()+str(i).encode())
        a=ins("attachment",guid=f"at_0_MADEUP-{g}-{i}",original_guid=f"at_0_MADEUP-{g}-{i}",created_date=now,filename=f.replace(os.path.expanduser("~"),"~"),uti="com.apple.m4a-audio" if kind=="voice" else "public.png",mime_type="audio/x-m4a" if kind=="voice" else "image/png",transfer_state=5,is_outgoing=me,transfer_name=os.path.basename(f),total_bytes=0 if gone else os.path.getsize(f))
        ins("message_attachment_join",message_id=m,attachment_id=a); print(g,i,kind,"GONE" if gone else os.path.getsize(f))
c.commit(); print("messages",ex("select count(*) from message").fetchone())

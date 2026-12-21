package org.rustsync.fixture15;
import android.app.Activity;
import android.content.*;
import android.net.Uri;
import android.provider.MediaStore;
import java.util.*;
public class Send extends Activity {
 public void onCreate(android.os.Bundle state) {
  super.onCreate(state);
  ArrayList<Uri> files=new ArrayList<>();
  for(int i=1;i<=2;i++){
   ContentValues v=new ContentValues();
   v.put("_display_name","rustsync-fixture15-"+i+".txt");
   v.put("mime_type","text/plain");
   Uri u=getContentResolver().insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI,v);
   try(java.io.OutputStream out=getContentResolver().openOutputStream(u)){
    out.write(("test-file-"+i).getBytes());
   }catch(Exception e){throw new RuntimeException(e);}
   android.util.Log.i("Fixture15","created "+u);
   files.add(u);
  }
  startActivity(new Intent(Intent.ACTION_SEND_MULTIPLE).setPackage("org.rustsync.mobile.test")
    .setType("text/plain").putParcelableArrayListExtra(Intent.EXTRA_STREAM,files)
    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION));
  finish();
 }
}
